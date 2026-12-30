//! Выпуски: черновик, согласованная редакция, работа, готовность, публикация и закрытие.
//! Снимок обещания, история и доказательства хранятся отдельно от доски и переписки.

mod authority;
mod create;
mod model;
mod store;
mod update;

pub use authority::{Binding, bind, revoke};
pub(crate) use authority::{check_adoption, project_for};
pub(crate) use create::create;
pub use update::ingest_trusted_publication;
pub(crate) use update::{
    abandon_in_tx, evidence, queue_decision_in_tx, readiness, run_job, stage, update,
};

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::session_tools::{Caller, ToolContext, ToolError, parse_arguments};

/// Граница доверенного приёма факта публикации: вызывается только кодом хаба,
/// не MCP и не HTTP. Агент не может назвать свидетельство проверенным.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationIdentity {
    pub project_id: Option<Uuid>,
    pub release_id: Uuid,
    pub revision: i64,
    pub build_id: String,
}

fn hidden() -> ToolError {
    model::hidden()
}

fn conflict(message: &str) -> ToolError {
    model::conflict(message)
}

fn invalid(message: &str) -> ToolError {
    model::invalid(message)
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
    history_limit: Option<i64>,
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
        "select jsonb_build_object('id',id,'project_id',project_id,'version',version,
            'state',state,'revision',revision,'agreed_revision',agreed_revision)
         from releases where owner_id=$1 and memory_domain=$2 and ($5::uuid is null or id<$5)
           and (project_id=$3 or ($6 and project_id is null and creator_id=$4))
         order by id desc limit 51",
    )
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(scope.project)
    .bind(caller.conversation_id)
    .bind(args.before)
    .bind(args.project_id.is_none())
    .fetch_all(&mut *tx)
    .await?;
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
    let limit = model::history_limit(args.history_limit)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, false).await?;
    let result = store::view_detail(&mut tx, caller, &scope, args.release_id, limit).await?;
    tx.commit().await?;
    Ok(result)
}
