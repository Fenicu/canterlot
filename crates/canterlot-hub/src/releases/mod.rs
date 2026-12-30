//! Черновики выпусков. У первой редакции собственный снимок обещаний:
//! при чтении не обращаемся ни к переписке, ни к текущему тексту доски.

mod authority;
mod create;

pub use authority::{Binding, bind, revoke};
pub(crate) use authority::{check_adoption, project_for};
pub(crate) use create::create;

/// Граница доверенного приёма факта публикации: вызывается только кодом хаба,
/// не MCP и не HTTP. Агент не может назвать свидетельство проверенным.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationIdentity {
    pub project_id: Option<Uuid>,
    pub release_id: Uuid,
    pub revision: i64,
    pub build_id: String,
}

/// Временная заглушка RED-контроля; реализация принимает факт под замками.
pub async fn ingest_trusted_publication(
    _pool: &sqlx::PgPool,
    _owner: Uuid,
    _domain: &str,
    _identity: &PublicationIdentity,
    _correlation: Uuid,
) -> Result<Value, ToolError> {
    Err(ToolError::new(ToolErrorCode::Internal))
}

use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::session_tools::{Caller, ToolContext, ToolError, ToolErrorCode, parse_arguments};

fn hidden() -> ToolError {
    ToolError::new(ToolErrorCode::ReleaseNotFound)
}

fn invalid(message: &str) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message)
}

fn conflict(message: &str) -> ToolError {
    ToolError::with_message(ToolErrorCode::ReleaseConflict, message)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    project_id: Option<Uuid>,
    before: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Get {
    release_id: Uuid,
}

pub(crate) async fn list(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: List = parse_arguments("release_list", args)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, false).await?;
    if args.project_id.is_some() && args.project_id != scope.project {
        return Err(hidden());
    }
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "select jsonb_build_object('id',id,'project_id',project_id,'version',version,'state','draft','revision',1)
         from releases where owner_id=$1 and memory_domain=$2 and ($5::uuid is null or id<$5)
           and (project_id=$3 or ($6 and project_id is null and creator_id=$4))
         order by id desc limit 51",
    )
    .bind(caller.owner_id).bind(&scope.domain).bind(scope.project).bind(caller.conversation_id)
    .bind(args.before).bind(args.project_id.is_none()).fetch_all(&mut *tx).await?;
    let next = if rows.len() > 50 {
        rows.pop();
        Some(rows[49]["id"].clone())
    } else {
        None
    };
    tx.commit().await?;
    Ok(json!({"project_id":scope.project, "releases":rows, "next_before":next}))
}

pub(crate) async fn get(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: Get = parse_arguments("release_get", args)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, false).await?;
    let result = view(&mut tx, caller, &scope, args.release_id).await?;
    tx.commit().await?;
    Ok(result)
}

async fn view(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &authority::Scope,
    id: Uuid,
) -> Result<Value, ToolError> {
    sqlx::query_scalar(
        "select jsonb_build_object('id',r.id,'project_id',r.project_id,'version',r.version,
            'goal',r.goal,'state','draft','revision',1,'tasks',coalesce((
                select jsonb_agg(jsonb_build_object('title',title,'acceptance',acceptance,
                    'task_id',task_id,'revision',task_revision) order by position)
                from release_members where release_id=r.id), '[]'::jsonb))
         from releases r where r.id=$1 and r.owner_id=$2 and r.memory_domain=$3
           and (r.project_id=$4 or (r.project_id is null and r.creator_id=$5))",
    )
    .bind(id)
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(scope.project)
    .bind(caller.conversation_id)
    .fetch_optional(conn)
    .await?
    .ok_or_else(hidden)
}
