//! MCP-чтение диагностики машины и применимости её конфигурации.
//!
//! Инструменты только читают проекцию хаба под правами вызывающей сессии:
//! владелец и разговор берутся из живого исполнения, чужая машина неотличима
//! от несуществующей, а в ошибки не попадают имена и значения аргументов.

use chrono::Utc;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Caller, ToolContext, ToolError, ToolErrorCode, access};
use crate::config::MachinesConfig;
use crate::diagnostics::reader::{self, ProjectionError, ProjectionInput};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticsArgs {
    machine: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreflightArgs {
    machine: Option<String>,
}

fn parse_args<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments).map_err(|_| ToolError::new(ToolErrorCode::InvalidArguments))
}

fn invalid() -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments)
}

fn map_projection_error(error: ProjectionError) -> ToolError {
    match error {
        ProjectionError::NotFound => ToolError::new(ToolErrorCode::MachineNotFound),
        ProjectionError::InvalidCursor | ProjectionError::InvalidLimit => invalid(),
        ProjectionError::Db(error) => ToolError::from(error),
    }
}

/// Названная машина — только своя или раннер своей несущей с действующим ключом.
/// Чужая, отсутствующая и неоднозначная цель отвечают одинаково, без имени в тексте.
async fn resolve_machine(
    conn: &mut PgConnection,
    caller: &Caller,
    requested: Option<&str>,
) -> Result<Uuid, ToolError> {
    let Some(requested) = requested else {
        return Ok(caller.machine_id);
    };
    let requested = requested.trim();
    if requested.is_empty() {
        return Err(ToolError::new(ToolErrorCode::MachineNotFound));
    }
    let rows: Vec<(Uuid, String, String, Option<Uuid>, bool)> = sqlx::query_as(
        "select m.id,m.name,m.role,m.parent_machine_id,
                exists(select 1 from machine_credentials c
                        where c.machine_id=m.id and c.revoked_at is null)
         from machines m where m.owner_id=$1 order by m.name,m.id",
    )
    .bind(caller.owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let by_id = Uuid::parse_str(requested).ok();
    let exact: Vec<&(Uuid, String, String, Option<Uuid>, bool)> = rows
        .iter()
        .filter(|row| Some(row.0) == by_id || row.1 == requested)
        .collect();
    let folded: Vec<&(Uuid, String, String, Option<Uuid>, bool)> = rows
        .iter()
        .filter(|row| row.1.eq_ignore_ascii_case(requested))
        .collect();
    let found = match (exact.as_slice(), folded.as_slice()) {
        ([one], _) | ([], [one]) => *one,
        _ => return Err(ToolError::new(ToolErrorCode::MachineNotFound)),
    };
    if found.0 == caller.machine_id {
        return Ok(found.0);
    }
    if found.2 == "runner" && found.3 == Some(caller.machine_id) && found.4 {
        Ok(found.0)
    } else {
        Err(ToolError::new(ToolErrorCode::MachineNotFound))
    }
}

async fn target_machine(
    context: &ToolContext,
    caller: &Caller,
    requested: Option<&str>,
) -> Result<Uuid, ToolError> {
    let mut conn = context.pool.acquire().await?;
    let _session = access::caller_in_tx(&mut conn, caller.owner_id, caller.conversation_id).await?;
    resolve_machine(&mut conn, caller, requested).await
}

pub async fn diagnostics(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: DiagnosticsArgs = parse_args(arguments)?;
    let limit = args.limit.unwrap_or(reader::DEFAULT_LIMIT);
    if !(1..=reader::MAX_LIMIT).contains(&limit) {
        return Err(invalid());
    }
    let machine = target_machine(context, caller, args.machine.as_deref()).await?;
    let view = reader::machine_diagnostics(
        &context.pool,
        ProjectionInput {
            owner_id: caller.owner_id,
            machine_id: machine,
            registry: Some(&context.registry),
            now: Utc::now(),
            limit,
            cursor: args.cursor.as_deref(),
            stale_after: Some(MachinesConfig::default().metrics_stale_after),
        },
    )
    .await
    .map_err(map_projection_error)?;
    serde_json::to_value(view).map_err(|_| ToolError::new(ToolErrorCode::Internal))
}

pub async fn config_preflight(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: PreflightArgs = parse_args(arguments)?;
    let machine = target_machine(context, caller, args.machine.as_deref()).await?;
    let view = reader::machine_diagnostics(
        &context.pool,
        ProjectionInput {
            owner_id: caller.owner_id,
            machine_id: machine,
            registry: Some(&context.registry),
            now: Utc::now(),
            limit: 1,
            cursor: None,
            stale_after: Some(MachinesConfig::default().metrics_stale_after),
        },
    )
    .await
    .map_err(map_projection_error)?;
    Ok(json!({
        "machine": view.machine,
        "generated_at": view.generated_at,
        "versions": view.versions,
        "capabilities": view.capabilities,
        "configuration": view.configuration,
    }))
}
