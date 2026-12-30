//! Вызовы инструментов агента (план 2c, задача 4).
//!
//! Агент действует только на свою сессию: разговор и владелец выводятся
//! из живого исполнения и поколения на вызвавшей машине, а не из аргументов.
//! Текст пресетов — данные уровня сообщения: в журнал попадают только
//! идентификатор вызова, инструмент, исполнение и код итога.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use canterlot_proto::{limits::MAX_AGENT_CALL_BYTES, worker::v1::*};
use serde::Deserialize;
use sqlx::Row;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::{AGENT_CALLS_PER_MACHINE, HubGrpc, auth};

/// Слоты одновременных вызовов агента на машину: ожидание инструмента держит слот
/// до ответа, поэтому без предела один воркер занимает пул базы сотнями опросов.
#[derive(Clone, Default)]
pub(super) struct AgentSlots(Arc<Mutex<HashMap<Uuid, Weak<Semaphore>>>>);

impl AgentSlots {
    #[allow(clippy::result_large_err)]
    fn acquire(&self, machine: Uuid) -> Result<OwnedSemaphorePermit, Status> {
        let mut slots = self.0.lock().unwrap_or_else(|error| error.into_inner());
        slots.retain(|_, slot| slot.strong_count() > 0);
        let semaphore = slots
            .get(&machine)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let semaphore = Arc::new(Semaphore::new(AGENT_CALLS_PER_MACHINE));
                slots.insert(machine, Arc::downgrade(&semaphore));
                semaphore
            });
        semaphore
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("agent_call_limit"))
    }
}

/// Аргументы `presets.list`: без `id` — сводки, с `id` — пресет с текстом.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    id: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

/// Аргументы `presets.save`: без `id` — создание, с `id` — правка
/// (`base_revision` обязателен).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveArgs {
    id: Option<String>,
    title: String,
    description: Option<String>,
    text: String,
    base_revision: Option<i64>,
    #[serde(
        default,
        deserialize_with = "crate::session_tools::settings_evidence::deserialize_read_proof"
    )]
    read_proof: crate::session_tools::settings_evidence::ProofArg,
    operation_key: Option<String>,
}

#[derive(Debug)]
enum SaveUpdateError {
    Preset(crate::presets::PresetError),
    Agent { code: String, message: String },
}

impl From<crate::presets::PresetError> for SaveUpdateError {
    fn from(error: crate::presets::PresetError) -> Self {
        Self::Preset(error)
    }
}

impl From<sqlx::Error> for SaveUpdateError {
    fn from(error: sqlx::Error) -> Self {
        Self::Preset(crate::presets::PresetError::Db(error))
    }
}

impl From<crate::idempotency::IdempotencyConflict> for SaveUpdateError {
    fn from(error: crate::idempotency::IdempotencyConflict) -> Self {
        Self::Preset(error.into())
    }
}

impl crate::db::TransientError for SaveUpdateError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Preset(error) => crate::db::TransientError::is_transient(error),
            Self::Agent { .. } => false,
        }
    }
}

/// Аргументы `presets.apply`: ссылка на пресет своей сессии.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyArgs {
    id: String,
}

fn ok(result: serde_json::Value) -> AgentCallResponse {
    AgentCallResponse {
        result_json: result.to_string(),
        error_code: String::new(),
        error_message: String::new(),
    }
}

fn err(code: &str, message: String) -> AgentCallResponse {
    AgentCallResponse {
        result_json: String::new(),
        error_code: code.to_owned(),
        error_message: message,
    }
}

fn preset_error(error: crate::presets::PresetError) -> Result<AgentCallResponse, Status> {
    use crate::presets::PresetError as E;
    Ok(match error {
        E::NotFound => err("preset_not_found", "Пресет не найден".into()),
        E::Builtin => err(
            "preset_builtin",
            "Встроенный пресет нельзя изменить или удалить".into(),
        ),
        E::RevisionConflict { current } => err(
            "preset_revision_conflict",
            format!("Пресет уже изменён (текущая версия {current})"),
        ),
        E::TitleTaken => err(
            "preset_title_taken",
            "Пресет с таким названием уже есть".into(),
        ),
        E::LimitReached => err("preset_limit_reached", "Слишком много пресетов".into()),
        E::Invalid { field } => err("preset_invalid", format!("Некорректный пресет ({field})")),
        E::IdempotencyConflict => err(
            "idempotency_conflict",
            "Ключ идемпотентности уже использован с другим запросом".into(),
        ),
        E::Db(_) => return Err(Status::internal("database")),
    })
}

/// Вызов инструмента агента: авторизация по машине, исполнение обязано быть
/// живым на вызвавшей машине; доменные ошибки — кодами в ответе, а не статусом.
pub async fn agent_call(
    grpc: &HubGrpc,
    mut request: Request<AgentCallRequest>,
) -> Result<Response<AgentCallResponse>, Status> {
    auth::intercept(&grpc.pool, &mut request).await?;
    let machine_id = request
        .extensions()
        .get::<auth::AuthenticatedMachine>()
        .expect("authenticated machine")
        .machine_id;
    let _permit = grpc.agent_slots.acquire(machine_id)?;
    let body = request.into_inner();
    let outcome = handle(grpc, machine_id, &body).await?;
    Ok(Response::new(outcome))
}

async fn handle(
    grpc: &HubGrpc,
    machine_id: Uuid,
    body: &AgentCallRequest,
) -> Result<AgentCallResponse, Status> {
    let call_id = match body.call_id.parse::<Uuid>() {
        Ok(id) => id,
        Err(_) => {
            tracing::info!(kind = "agent_call", tool = %body.tool, outcome = "invalid_arguments", "agent call rejected");
            return Ok(err("invalid_arguments", "Некорректный вызов".into()));
        }
    };
    if body.arguments_json.len() > MAX_AGENT_CALL_BYTES {
        tracing::info!(kind = "agent_call", tool = %body.tool, call_id = %call_id, outcome = "too_large", "agent call rejected");
        let message = if matches!(
            body.tool.as_str(),
            "presets.save" | "settings.propose_preset"
        ) {
            "Превышен допустимый размер данных; измените пресет в приложении: /presets".into()
        } else {
            "Превышен допустимый размер данных".into()
        };
        return Ok(err("too_large", message));
    }
    let arguments: serde_json::Value =
        serde_json::from_str(&body.arguments_json).unwrap_or(serde_json::Value::Null);
    if !arguments.is_object() {
        tracing::info!(kind = "agent_call", tool = %body.tool, call_id = %call_id, outcome = "invalid_arguments", "agent call rejected");
        return Ok(err("invalid_arguments", "Некорректный вызов".into()));
    }
    let execution_id = body.execution_id.parse::<Uuid>().unwrap_or(Uuid::nil());
    let generation = i64::try_from(body.generation).unwrap_or(-1);
    let live: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select c.id, c.owner_id from executions e
         join conversations c on c.id = e.conversation_id
         where e.id = $1 and e.generation = $2
           and e.state not in ('stopped', 'failed') and c.machine_id = $3",
    )
    .bind(execution_id)
    .bind(generation)
    .bind(machine_id)
    .fetch_optional(&grpc.pool)
    .await
    .map_err(|_| Status::internal("database"))?;
    let Some((conversation_id, owner_id)) = live else {
        tracing::info!(kind = "agent_call", tool = %body.tool, call_id = %call_id, execution_id = %body.execution_id, outcome = "execution_not_live", "agent call rejected");
        return Ok(err(
            "execution_not_live",
            "Исполнение не запущено на этой машине".into(),
        ));
    };
    let response = match body.tool.as_str() {
        "presets.list" => {
            list(
                &grpc.pool,
                owner_id,
                conversation_id,
                execution_id,
                machine_id,
                arguments,
            )
            .await?
        }
        "presets.save" => {
            save(
                &grpc.pool,
                owner_id,
                conversation_id,
                execution_id,
                machine_id,
                &call_id,
                arguments,
            )
            .await?
        }
        "presets.apply" => {
            apply(&grpc.pool, owner_id, conversation_id, &call_id, arguments).await?
        }
        tool if crate::session_tools::is_tool(tool) => {
            let caller = crate::session_tools::Caller {
                owner_id,
                conversation_id,
                execution_id,
                machine_id,
                call_id,
            };
            let context = crate::session_tools::ToolContext {
                pool: grpc.pool.clone(),
                config: grpc.session_tools.clone(),
                memory: grpc.memory.clone(),
                limits: grpc.limits.clone(),
                settle: grpc.settle,
                alarms_enabled: grpc.alarms_enabled,
                nudge_enabled: grpc.nudge_enabled,
                routing_enabled: grpc.routing_enabled,
                routing_stale: grpc.routing_stale,
                routing_queue_horizon: grpc.routing_queue_horizon,
                spawn_queue: grpc.spawn_queue.clone(),
                guards: grpc.guards.clone(),
                dispatcher: grpc.dispatcher.clone(),
                cloud: grpc.cloud.clone(),
                registry: grpc.registry.clone(),
                shutdown: grpc.shutdown.clone(),
            };
            // Полный журнал задачи лежит в хранилище блобов, которого у `ToolContext` нет.
            let outcome = if tool == "job.log" {
                crate::session_tools::inplace_jobs::log(
                    &context,
                    &caller,
                    arguments,
                    grpc.blobs.as_deref(),
                )
                .await
            } else if tool == "routing.preview"
                && arguments["go_intent"]["kind"] == "native_auto"
                && grpc.go_native_execution
            {
                Box::pin(crate::session_tools::spawn::native::preview(
                    &context,
                    &caller,
                    arguments,
                    grpc.installation.restore_generation,
                ))
                .await
            } else if tool == "settings.read" {
                Box::pin(
                    crate::session_tools::settings_change::read_setting_authenticated(
                        &context,
                        &caller,
                        arguments,
                        crate::session_tools::owner_settings::GoLiveReadContext {
                            enabled: grpc.go_native_execution,
                            direct_poll: grpc.go_direct_poll,
                            restore_generation: grpc.installation.restore_generation,
                        },
                    ),
                )
                .await
            } else if tool == "settings.propose" {
                Box::pin(
                    crate::session_tools::settings_change::propose_setting_authenticated(
                        &context,
                        &caller,
                        arguments,
                        crate::session_tools::owner_settings::GoLiveReadContext {
                            enabled: grpc.go_native_execution,
                            direct_poll: grpc.go_direct_poll,
                            restore_generation: grpc.installation.restore_generation,
                        },
                    ),
                )
                .await
            } else if tool == "sessions.spawn" && grpc.go_native_execution {
                #[cfg(not(feature = "testkit"))]
                let release = canterlot_proto::release::ReleaseGates::RELEASE;
                #[cfg(feature = "testkit")]
                let release =
                    canterlot_proto::release::ReleaseGates::tests_with_go_native_execution();
                Box::pin(crate::session_tools::spawn::authenticated_spawn(
                    &context,
                    &caller,
                    arguments,
                    crate::session_tools::spawn::native::Runtime {
                        restore: grpc.installation.restore_generation,
                        release,
                    },
                ))
                .await
            } else {
                crate::session_tools::call(&context, &caller, tool, arguments).await
            };
            match outcome {
                Ok(result) => ok(result),
                Err(error) => err(error.code.as_str(), error.text()),
            }
        }
        _ => err("unknown_tool", "Неизвестный инструмент".into()),
    };
    tracing::info!(kind = "agent_call", tool = %body.tool, call_id = %call_id, execution_id = %execution_id, outcome = if response.error_code.is_empty() { "ok" } else { response.error_code.as_str() }, "agent call answered");
    Ok(response)
}

async fn applied_and_pending(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    conversation: Uuid,
) -> Result<(crate::presets::AppliedPreset, Option<String>), Status> {
    let row = sqlx::query(
        "select instruction_profile, instruction_preset_revision,
                pending_settings->>'instruction_profile' as pending
         from conversations where id = $1",
    )
    .bind(conversation)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| Status::internal("database"))?;
    let reference: String = row
        .try_get("instruction_profile")
        .map_err(|_| Status::internal("database"))?;
    let revision: Option<i64> = row
        .try_get("instruction_preset_revision")
        .map_err(|_| Status::internal("database"))?;
    let pending: Option<String> = row
        .try_get("pending")
        .map_err(|_| Status::internal("database"))?;
    let applied = crate::presets::applied_in_tx(&mut *conn, owner, &reference, revision)
        .await
        .map_err(|error| match error {
            crate::presets::PresetError::Db(_) => Status::internal("database"),
            _ => Status::internal("preset resolve failed"),
        })?;
    Ok((applied, pending))
}

/// Режим и глубина сессии вызывающего агента для правил пресетов.
struct CallerSession {
    read_only: bool,
    delegated: bool,
}

async fn caller_session(pool: &sqlx::PgPool, conversation: Uuid) -> Result<CallerSession, Status> {
    let (read_only, delegated): (bool, bool) = sqlx::query_as(
        "select permission_mode='read_only'
                  or coalesce(pending_settings->>'permission_mode','')='read_only',
                spawn_depth>0
         from conversations where id=$1",
    )
    .bind(conversation)
    .fetch_one(pool)
    .await
    .map_err(|_| Status::internal("database"))?;
    Ok(CallerSession {
        read_only,
        delegated,
    })
}

const PRESET_LIST_DEFAULT_LIMIT: usize = 20;
const PRESET_LIST_MAX_LIMIT: usize = 50;
const PRESET_TEXT_JSON_BUDGET: usize = 12_000;
const PRESET_PAGE_BYTES: usize = crate::session_tools::owner_settings::MAX_SETTINGS_PAGE_BYTES;

#[derive(Clone)]
struct PresetIdentity {
    owner_id: Uuid,
    conversation_id: Uuid,
    execution_id: Uuid,
    machine_id: Uuid,
    rights_fingerprint: String,
}

struct PresetCatalogSnapshot {
    summaries: Vec<crate::presets::PresetSummary>,
    applied: serde_json::Value,
    pending: serde_json::Value,
    fingerprint: String,
}

fn preset_refresh_error() -> AgentCallResponse {
    err(
        "invalid_arguments",
        "refresh_selection: read canterlot_presets_list again".into(),
    )
}

fn preset_wire_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

fn preset_json_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn next_preset_text_end(text: &str, start: usize, budget: usize) -> usize {
    let mut escaped = 0_usize;
    let mut end = start;
    for (offset, ch) in text[start..].char_indices() {
        let size = preset_json_char_len(ch);
        if end > start && escaped + size > budget {
            break;
        }
        escaped += size;
        end = start + offset + ch.len_utf8();
    }
    if end == start && start < text.len() {
        end = start + text[start..].chars().next().map_or(0, char::len_utf8);
    }
    end
}

fn preset_text_parts(text: &str, budget: usize) -> usize {
    let mut parts = 0;
    let mut offset = 0;
    while offset < text.len() {
        let end = next_preset_text_end(text, offset, budget);
        offset = end;
        parts += 1;
    }
    parts.max(1)
}

struct PresetTextChunk<'a> {
    part: usize,
    parts: usize,
    offset: usize,
    end: usize,
    total_bytes: usize,
    content_hash: &'a str,
    revision: i64,
    complete: bool,
    content: &'a str,
}

struct PresetTextAnswer<'a> {
    metadata: &'a crate::presets::Preset,
    applied: &'a serde_json::Value,
    pending: &'a serde_json::Value,
    chunk: PresetTextChunk<'a>,
}

fn preset_text_answer(
    page: PresetTextAnswer<'_>,
    next_cursor: &serde_json::Value,
    proof: &serde_json::Value,
) -> serde_json::Value {
    let PresetTextAnswer {
        metadata,
        applied,
        pending,
        chunk,
    } = page;
    serde_json::json!({
        "presets": [],
        "presets_omitted": true,
        "applied": applied,
        "pending": pending,
        "preset": metadata,
        "value_complete": chunk.complete,
        "next_cursor": next_cursor,
        "read_proof": proof,
        "text_read": {
            "field": "text",
            "part": chunk.part,
            "parts": chunk.parts,
            "offset": chunk.offset,
            "end": chunk.end,
            "total_bytes": chunk.total_bytes,
            "sha256": chunk.content_hash,
            "revision": chunk.revision,
            "complete": chunk.complete,
            "content": chunk.content,
            "next_cursor": next_cursor,
        },
    })
}

fn preset_too_large_error(catalog: bool) -> AgentCallResponse {
    let message = if catalog {
        "Превышен допустимый размер данных; откройте пресеты в приложении: /presets"
    } else {
        "Превышен допустимый размер данных; откройте пресет в приложении: /presets"
    };
    err("too_large", message.into())
}

async fn finish_preset_text_page(
    conn: &mut sqlx::PgConnection,
    identity: &PresetIdentity,
    caller: &crate::session_tools::Caller,
    binding: &crate::session_tools::settings_evidence::EvidenceBinding,
    mut answer: serde_json::Value,
    complete: bool,
    next_state: Option<crate::session_tools::owner_settings::PresetTextState>,
) -> Result<AgentCallResponse, Status> {
    if preset_wire_len(&answer) > PRESET_PAGE_BYTES {
        return Ok(preset_too_large_error(false));
    }
    if complete {
        let token = crate::session_tools::settings_evidence::issue_read_proof(
            conn,
            caller,
            &identity.rights_fingerprint,
            binding,
        )
        .await
        .map_err(|_| Status::internal("database"))?;
        answer["read_proof"] = serde_json::json!(token);
    } else {
        let Some(state) = next_state else {
            return Err(Status::internal("preset continuation"));
        };
        let preset_id = state.preset_id;
        let token = crate::session_tools::owner_settings::store_preset_text_cursor(state);
        answer["next_cursor"] = serde_json::json!(token);
        answer["text_read"]["next_cursor"] = serde_json::json!(token);
        crate::session_tools::settings_evidence::mark_read_incomplete(
            conn,
            caller,
            "preset",
            Some(preset_id),
        )
        .await
        .map_err(|_| Status::internal("database"))?;
    }
    Ok(ok(answer))
}

fn preset_binding_hash(
    binding: &crate::session_tools::settings_evidence::EvidenceBinding,
) -> String {
    crate::session_tools::settings_evidence::hash_json(&serde_json::json!({
        "kind": binding.kind,
        "resource_id": binding.resource_id,
        "projection_hash": binding.projection_hash,
        "visible_revision": binding.visible_revision,
        "basis_hash": binding.basis_hash(),
        "access_fingerprint": binding.access_fingerprint,
    }))
}

async fn preset_identity(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    conversation: Uuid,
    execution_id: Uuid,
    machine_id: Uuid,
) -> Result<PresetIdentity, Status> {
    let caller = crate::session_tools::Caller {
        owner_id: owner,
        conversation_id: conversation,
        execution_id,
        machine_id,
        call_id: Uuid::nil(),
    };
    let role = crate::session_tools::owner_settings::current_role(conn, &caller)
        .await
        .map_err(|_| Status::internal("database"))?;
    let rights_fingerprint = role.rights_fingerprint(owner, conversation);
    Ok(PresetIdentity {
        owner_id: owner,
        conversation_id: conversation,
        execution_id,
        machine_id,
        rights_fingerprint,
    })
}

fn identity_matches(
    state_owner: Uuid,
    state_conversation: Uuid,
    state_execution: Uuid,
    state_machine: Uuid,
    state_rights: &str,
    identity: &PresetIdentity,
) -> bool {
    state_owner == identity.owner_id
        && state_conversation == identity.conversation_id
        && state_execution == identity.execution_id
        && state_machine == identity.machine_id
        && state_rights == identity.rights_fingerprint
}

async fn preset_catalog_snapshot(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    conversation: Uuid,
) -> Result<PresetCatalogSnapshot, Status> {
    let mut summaries = crate::presets::list(conn, owner)
        .await
        .map_err(|_| Status::internal("database"))?;
    hide_foreign_authors(conn, conversation, summaries.iter_mut()).await?;
    let (applied, pending) = applied_and_pending(conn, owner, conversation).await?;
    let applied = serde_json::to_value(applied).map_err(|_| Status::internal("database"))?;
    let pending = serde_json::to_value(pending).map_err(|_| Status::internal("database"))?;
    let mut keys = vec![crate::session_tools::owner_settings::role_dependency_key(
        conversation,
    )];
    for summary in &summaries {
        if let Ok(id) = summary.id.parse::<Uuid>() {
            keys.push(format!("value:preset:{id}"));
        }
    }
    let dependencies = crate::session_tools::settings_evidence::dependency_snapshot(conn, &keys)
        .await
        .map_err(|_| Status::internal("database"))?;
    let fingerprint = crate::session_tools::settings_evidence::hash_json(&serde_json::json!({
        "summaries": &summaries,
        "applied": &applied,
        "pending": &pending,
        "dependencies": dependencies,
    }));
    Ok(PresetCatalogSnapshot {
        summaries,
        applied,
        pending,
        fingerprint,
    })
}

fn catalog_answer(
    snapshot: &PresetCatalogSnapshot,
    offset: usize,
    limit: usize,
    take: usize,
    next_cursor: &serde_json::Value,
) -> serde_json::Value {
    let total = snapshot.summaries.len();
    let has_more = offset + take < total;
    serde_json::json!({
        "presets": &snapshot.summaries[offset..offset + take],
        "applied": &snapshot.applied,
        "pending": &snapshot.pending,
        "value_complete": !has_more,
        "next_cursor": next_cursor,
        "page": {
            "offset": offset,
            "limit": limit,
            "count": take,
            "total": total,
            "has_more": has_more,
            "next_cursor": next_cursor,
        }
    })
}

async fn list(
    pool: &sqlx::PgPool,
    owner: Uuid,
    conversation: Uuid,
    execution_id: Uuid,
    machine_id: Uuid,
    arguments: serde_json::Value,
) -> Result<AgentCallResponse, Status> {
    let args: ListArgs = match serde_json::from_value(arguments) {
        Ok(args) => args,
        Err(_) => return Ok(err("invalid_arguments", "Некорректный вызов".into())),
    };
    if let Some(limit) = args.limit
        && !(1..=PRESET_LIST_MAX_LIMIT as u32).contains(&limit)
    {
        return Ok(err("invalid_arguments", "Некорректный вызов".into()));
    }
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| Status::internal("database"))?;
    let identity =
        preset_identity(&mut conn, owner, conversation, execution_id, machine_id).await?;

    if let Some(cursor) = args.cursor.as_deref() {
        if let Some(id) = args.id.as_deref() {
            let Some(state) = crate::session_tools::owner_settings::load_preset_text_cursor(cursor)
            else {
                return Ok(preset_refresh_error());
            };
            let Ok(reference) = crate::presets::PresetRef::parse(id) else {
                return Ok(preset_refresh_error());
            };
            let crate::presets::PresetRef::Custom(preset_id) = reference else {
                return Ok(preset_refresh_error());
            };
            if state.preset_id != preset_id
                || !identity_matches(
                    state.owner_id,
                    state.conversation_id,
                    state.execution_id,
                    state.machine_id,
                    &state.rights_fingerprint,
                    &identity,
                )
            {
                return Ok(preset_refresh_error());
            }
            return preset_text_resume(&mut conn, &identity, &state).await;
        }
        let Some(state) = crate::session_tools::owner_settings::load_preset_catalog_cursor(cursor)
        else {
            return Ok(preset_refresh_error());
        };
        if !identity_matches(
            state.owner_id,
            state.conversation_id,
            state.execution_id,
            state.machine_id,
            &state.rights_fingerprint,
            &identity,
        ) {
            return Ok(preset_refresh_error());
        }
        if args
            .limit
            .is_some_and(|limit| limit as usize != state.limit)
        {
            return Ok(preset_refresh_error());
        }
        let restore_generation = preset_restore_generation(&mut conn).await?;
        if state.restore_generation != restore_generation {
            return Ok(preset_refresh_error());
        }
        let snapshot = preset_catalog_snapshot(&mut conn, owner, conversation).await?;
        if snapshot.fingerprint != state.fingerprint {
            return Ok(preset_refresh_error());
        }
        return preset_catalog_page(
            &snapshot,
            &identity,
            state.offset,
            state.limit,
            state.restore_generation,
        );
    }

    if let Some(id) = args.id.as_deref() {
        return preset_detail_initial(&mut conn, &identity, id).await;
    }
    let limit = args
        .limit
        .map_or(PRESET_LIST_DEFAULT_LIMIT, |value| value as usize);
    let restore_generation = preset_restore_generation(&mut conn).await?;
    let snapshot = preset_catalog_snapshot(&mut conn, owner, conversation).await?;
    preset_catalog_page(&snapshot, &identity, 0, limit, restore_generation)
}

fn preset_catalog_page(
    snapshot: &PresetCatalogSnapshot,
    identity: &PresetIdentity,
    offset: usize,
    limit: usize,
    restore_generation: Uuid,
) -> Result<AgentCallResponse, Status> {
    let total = snapshot.summaries.len();
    let start = offset.min(total);
    let mut take = (total - start).min(limit);
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            serde_json::Value::String("x".repeat(32))
        } else {
            serde_json::Value::Null
        };
        let mut answer = catalog_answer(snapshot, start, limit, take, &placeholder);
        if preset_wire_len(&answer) <= PRESET_PAGE_BYTES {
            if take == 0 && has_more {
                return Ok(preset_too_large_error(true));
            }
            if has_more {
                let token = crate::session_tools::owner_settings::store_preset_catalog_cursor(
                    crate::session_tools::owner_settings::PresetCatalogState {
                        owner_id: identity.owner_id,
                        conversation_id: identity.conversation_id,
                        execution_id: identity.execution_id,
                        machine_id: identity.machine_id,
                        rights_fingerprint: identity.rights_fingerprint.clone(),
                        fingerprint: snapshot.fingerprint.clone(),
                        restore_generation,
                        offset: start + take,
                        limit,
                        expires_at: chrono::Utc::now(),
                    },
                );
                answer["next_cursor"] = serde_json::json!(token);
                answer["page"]["next_cursor"] = serde_json::json!(token);
            }
            return Ok(ok(answer));
        }
        if take == 0 {
            return Ok(preset_too_large_error(true));
        }
        take -= 1;
    }
}

async fn preset_detail_initial(
    conn: &mut sqlx::PgConnection,
    identity: &PresetIdentity,
    id: &str,
) -> Result<AgentCallResponse, Status> {
    let reference = match crate::presets::PresetRef::parse(id) {
        Ok(reference) => reference,
        Err(_) => return Ok(err("preset_not_found", "Пресет не найден".into())),
    };
    let mut preset = match crate::presets::get(conn, identity.owner_id, &reference).await {
        Ok(preset) => preset,
        Err(error) => return preset_error(error),
    };
    hide_foreign_authors(conn, identity.conversation_id, [&mut preset.summary]).await?;
    let snapshot =
        preset_catalog_snapshot(conn, identity.owner_id, identity.conversation_id).await?;
    let caller = crate::session_tools::Caller {
        owner_id: identity.owner_id,
        conversation_id: identity.conversation_id,
        execution_id: identity.execution_id,
        machine_id: identity.machine_id,
        call_id: Uuid::nil(),
    };
    let custom_id = match reference {
        crate::presets::PresetRef::Custom(id) => Some(id),
        _ => None,
    };
    let text = preset.text.clone();
    let revision = preset.summary.revision.unwrap_or(1);
    let mut binding = None;
    if let (Some(preset_id), Some(text)) = (custom_id, text.as_deref()) {
        binding = Some(
            crate::session_tools::settings_change::preset_evidence_binding(
                conn,
                identity.owner_id,
                identity.conversation_id,
                preset_id,
                &preset.summary.title,
                text,
                revision,
            )
            .await
            .map_err(|_| Status::internal("database"))?,
        );
    } else if text.is_some() {
        return Ok(err("preset_not_found", "Пресет не найден".into()));
    }
    let proof_placeholder = if text.is_some() {
        serde_json::Value::String("x".repeat(32))
    } else {
        serde_json::Value::Null
    };
    let complete_with_catalog = serde_json::json!({
        "presets": &snapshot.summaries,
        "applied": &snapshot.applied,
        "pending": &snapshot.pending,
        "preset": &preset,
        "read_proof": &proof_placeholder,
        "value_complete": true,
        "next_cursor": serde_json::Value::Null,
    });
    if preset_wire_len(&complete_with_catalog) <= PRESET_PAGE_BYTES {
        let mut answer = complete_with_catalog;
        if let Some(binding) = binding.as_ref() {
            let token = crate::session_tools::settings_evidence::issue_read_proof(
                conn,
                &caller,
                &identity.rights_fingerprint,
                binding,
            )
            .await
            .map_err(|_| Status::internal("database"))?;
            answer["read_proof"] = serde_json::json!(token);
        }
        return Ok(ok(answer));
    }

    let complete_text = serde_json::json!({
        "presets": [],
        "presets_omitted": true,
        "applied": &snapshot.applied,
        "pending": &snapshot.pending,
        "preset": &preset,
        "read_proof": &proof_placeholder,
        "value_complete": true,
        "next_cursor": serde_json::Value::Null,
    });
    if preset_wire_len(&complete_text) <= PRESET_PAGE_BYTES {
        let mut answer = complete_text;
        if let (Some(binding), Some(_)) = (binding.as_ref(), text.as_deref()) {
            let token = crate::session_tools::settings_evidence::issue_read_proof(
                conn,
                &caller,
                &identity.rights_fingerprint,
                binding,
            )
            .await
            .map_err(|_| Status::internal("database"))?;
            answer["read_proof"] = serde_json::json!(token);
        }
        return Ok(ok(answer));
    }

    let Some(preset_id) = custom_id else {
        return Ok(preset_too_large_error(false));
    };
    let Some(text) = text.as_deref() else {
        return Ok(preset_refresh_error());
    };
    let Some(binding) = binding.as_ref() else {
        return Ok(preset_refresh_error());
    };
    let restore_generation = preset_restore_generation(conn).await?;
    let total_bytes = text.len();
    let content_hash = crate::presets::text_digest(text);
    let binding_hash = preset_binding_hash(binding);
    let total_parts = preset_text_parts(text, PRESET_TEXT_JSON_BUDGET);
    let end = next_preset_text_end(text, 0, PRESET_TEXT_JSON_BUDGET);
    let complete = total_parts == 1;
    let mut metadata = preset.clone();
    metadata.text = None;
    let next_placeholder = if complete {
        serde_json::Value::Null
    } else {
        serde_json::Value::String("x".repeat(32))
    };
    let proof_value = if complete {
        serde_json::Value::String("x".repeat(32))
    } else {
        serde_json::Value::Null
    };
    let answer = preset_text_answer(
        PresetTextAnswer {
            metadata: &metadata,
            applied: &snapshot.applied,
            pending: &snapshot.pending,
            chunk: PresetTextChunk {
                part: 1,
                parts: total_parts,
                offset: 0,
                end,
                total_bytes,
                content_hash: &content_hash,
                revision,
                complete,
                content: &text[..end],
            },
        },
        &next_placeholder,
        &proof_value,
    );
    let next_state = if complete {
        None
    } else {
        Some(crate::session_tools::owner_settings::PresetTextState {
            owner_id: identity.owner_id,
            conversation_id: identity.conversation_id,
            execution_id: identity.execution_id,
            machine_id: identity.machine_id,
            preset_id,
            rights_fingerprint: identity.rights_fingerprint.clone(),
            binding_hash,
            revision,
            content_hash,
            restore_generation,
            part: 2,
            total_parts,
            offset: end,
            total_bytes,
            budget: PRESET_TEXT_JSON_BUDGET,
            expires_at: chrono::Utc::now(),
        })
    };
    finish_preset_text_page(
        conn, identity, &caller, binding, answer, complete, next_state,
    )
    .await
}

async fn preset_restore_generation(conn: &mut sqlx::PgConnection) -> Result<Uuid, Status> {
    sqlx::query_scalar::<_, Uuid>("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| Status::internal("database"))?
        .ok_or_else(|| Status::internal("database"))
}

async fn preset_text_resume(
    conn: &mut sqlx::PgConnection,
    identity: &PresetIdentity,
    state: &crate::session_tools::owner_settings::PresetTextState,
) -> Result<AgentCallResponse, Status> {
    let reference = crate::presets::PresetRef::Custom(state.preset_id);
    let mut preset = match crate::presets::get_for(
        conn,
        identity.owner_id,
        &reference,
        crate::presets::PresetPurpose::Instructions,
    )
    .await
    {
        Ok(preset) => preset,
        Err(_) => return Ok(preset_refresh_error()),
    };
    hide_foreign_authors(conn, identity.conversation_id, [&mut preset.summary]).await?;
    let Some(text) = preset.text.as_deref() else {
        return Ok(preset_refresh_error());
    };
    let revision = preset.summary.revision.unwrap_or(1);
    let restore_generation = preset_restore_generation(conn).await?;
    let content_hash = crate::presets::text_digest(text);
    let binding = crate::session_tools::settings_change::preset_evidence_binding(
        conn,
        identity.owner_id,
        identity.conversation_id,
        state.preset_id,
        &preset.summary.title,
        text,
        revision,
    )
    .await
    .map_err(|_| Status::internal("database"))?;
    if revision != state.revision
        || text.len() != state.total_bytes
        || content_hash != state.content_hash
        || restore_generation != state.restore_generation
        || preset_binding_hash(&binding) != state.binding_hash
        || state.part < 2
        || state.part > state.total_parts
        || state.offset >= text.len()
        || preset_text_parts(text, state.budget) != state.total_parts
    {
        return Ok(preset_refresh_error());
    }
    let end = next_preset_text_end(text, state.offset, state.budget);
    let complete = state.part == state.total_parts;
    if complete != (end == text.len()) {
        return Ok(preset_refresh_error());
    }
    let caller = crate::session_tools::Caller {
        owner_id: identity.owner_id,
        conversation_id: identity.conversation_id,
        execution_id: identity.execution_id,
        machine_id: identity.machine_id,
        call_id: Uuid::nil(),
    };
    let (applied, pending) =
        applied_and_pending(conn, identity.owner_id, identity.conversation_id).await?;
    let applied = serde_json::to_value(applied).map_err(|_| Status::internal("database"))?;
    let pending = serde_json::to_value(pending).map_err(|_| Status::internal("database"))?;
    let mut metadata = preset.clone();
    metadata.text = None;
    let next_placeholder = if complete {
        serde_json::Value::Null
    } else {
        serde_json::Value::String("x".repeat(32))
    };
    let proof_value = if complete {
        serde_json::Value::String("x".repeat(32))
    } else {
        serde_json::Value::Null
    };
    let answer = preset_text_answer(
        PresetTextAnswer {
            metadata: &metadata,
            applied: &applied,
            pending: &pending,
            chunk: PresetTextChunk {
                part: state.part,
                parts: state.total_parts,
                offset: state.offset,
                end,
                total_bytes: state.total_bytes,
                content_hash: &state.content_hash,
                revision: state.revision,
                complete,
                content: &text[state.offset..end],
            },
        },
        &next_placeholder,
        &proof_value,
    );
    let next_state = if complete {
        None
    } else {
        Some(crate::session_tools::owner_settings::PresetTextState {
            owner_id: state.owner_id,
            conversation_id: state.conversation_id,
            execution_id: state.execution_id,
            machine_id: state.machine_id,
            preset_id: state.preset_id,
            rights_fingerprint: state.rights_fingerprint.clone(),
            binding_hash: state.binding_hash.clone(),
            revision: state.revision,
            content_hash: state.content_hash.clone(),
            restore_generation: state.restore_generation,
            part: state.part + 1,
            total_parts: state.total_parts,
            offset: end,
            total_bytes: state.total_bytes,
            budget: state.budget,
            expires_at: chrono::Utc::now(),
        })
    };
    finish_preset_text_page(
        conn, identity, &caller, &binding, answer, complete, next_state,
    )
    .await
}

/// Пресеты общие для владельца, а сессии чужого домена памяти (и сессии без домена) агенту не
/// видны (`session_tools::access`): у их авторства остаётся `by`, а id и название сессии
/// убираются. Владелец в PWA видит авторов полностью.
async fn hide_foreign_authors<'a>(
    conn: &mut sqlx::PgConnection,
    viewer: Uuid,
    summaries: impl IntoIterator<Item = &'a mut crate::presets::PresetSummary>,
) -> Result<(), Status> {
    let mut origins: Vec<&mut crate::presets::PresetOrigin> = summaries
        .into_iter()
        .flat_map(|summary| std::iter::once(&mut summary.created).chain(summary.last_edit.as_mut()))
        .filter(|origin| origin.conversation_id.is_some())
        .collect();
    if origins.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = origins
        .iter()
        .filter_map(|origin| origin.conversation_id)
        .collect();
    let hidden = crate::session_tools::access::hidden_from_in_tx(conn, viewer, &ids)
        .await
        .map_err(|_| Status::internal("database"))?;
    for origin in &mut origins {
        if origin
            .conversation_id
            .is_some_and(|id| hidden.contains(&id))
        {
            origin.conversation_id = None;
            origin.conversation_title = None;
        }
    }
    Ok(())
}

async fn save(
    pool: &sqlx::PgPool,
    owner: Uuid,
    conversation: Uuid,
    execution_id: Uuid,
    machine_id: Uuid,
    call_id: &Uuid,
    arguments: serde_json::Value,
) -> Result<AgentCallResponse, Status> {
    let args: SaveArgs = match serde_json::from_value(arguments) {
        Ok(args) => args,
        Err(_) => return Ok(err("invalid_arguments", "Некорректный вызов".into())),
    };
    if caller_session(pool, conversation).await?.read_only {
        return Ok(err(
            "read_only_session",
            "Сессия в режиме только чтения не меняет пресеты".into(),
        ));
    }
    let actor = crate::presets::Actor::Agent {
        conversation_id: conversation,
    };
    let caller = crate::session_tools::Caller {
        owner_id: owner,
        conversation_id: conversation,
        execution_id,
        machine_id,
        call_id: *call_id,
    };
    let operation = match crate::session_tools::settings_change::operation_key(
        args.operation_key.as_deref(),
        &caller,
    ) {
        Ok(key) => key,
        Err(error) => return Ok(err(error.code.as_str(), error.text())),
    };
    let key = if args.operation_key.is_some() {
        format!("agent:op:{conversation}:{operation}")
    } else {
        format!("agent:{call_id}")
    };
    if let Some(id) = args.id {
        match crate::presets::PresetRef::parse(&id) {
            Ok(crate::presets::PresetRef::Custom(uuid)) => {
                let Some(base_revision) = args.base_revision else {
                    return Ok(err("invalid_arguments", "Некорректный вызов".into()));
                };
                // Происхождение пресета не меняется правкой: проверка до транзакции не устаревает.
                let created_here: Option<bool> = sqlx::query_scalar(
                    "select origin='agent' and origin_conversation_id is not distinct from $3
                     from instruction_presets
                     where owner_id=$1 and id=$2 and purpose='instructions' and deleted_at is null",
                )
                .bind(owner)
                .bind(uuid)
                .bind(conversation)
                .fetch_optional(pool)
                .await
                .map_err(|_| Status::internal("database"))?;
                match created_here {
                    None => return Ok(err("preset_not_found", "Пресет не найден".into())),
                    Some(false) => {
                        return Ok(err(
                            "preset_read_only",
                            "Агент меняет только пресеты, созданные этой сессией".into(),
                        ));
                    }
                    Some(true) => {}
                }
                let title = args.title.clone();
                let description = args.description.clone();
                let text = args.text.clone();
                let read_proof = args.read_proof.clone();
                let request = serde_json::json!({
                    "id": uuid,
                    "title": title,
                    "description": description,
                    "text_sha256": crate::presets::text_digest(&text),
                    "base_revision": base_revision,
                    "purpose": crate::presets::PresetPurpose::Instructions,
                });
                let outcome = crate::idempotency::run_in_tx::<
                    crate::presets::Preset,
                    SaveUpdateError,
                    _,
                >(
                    pool,
                    owner,
                    &key,
                    "update_preset",
                    &request,
                    Some(conversation),
                    move |conn| {
                        let title = title.clone();
                        let description = description.clone();
                        let text = text.clone();
                        let read_proof = read_proof.clone();
                        Box::pin(async move {
                            crate::conversations::lock_owner(conn, owner).await?;
                            let read_only: Option<bool> = sqlx::query_scalar(
                                "select permission_mode='read_only'
                                        or coalesce(pending_settings->>'permission_mode','')='read_only'
                                   from conversations where id=$1",
                            )
                            .bind(conversation)
                            .fetch_optional(&mut *conn)
                            .await?;
                            if read_only != Some(false) {
                                return Err(SaveUpdateError::Agent {
                                    code: "read_only_session".into(),
                                    message: "Сессия в режиме только чтения не меняет пресеты"
                                        .into(),
                                });
                            }
                            let role =
                                crate::session_tools::owner_settings::current_role(
                                    conn, &caller,
                                )
                                .await
                                .map_err(|error| SaveUpdateError::Agent {
                                    code: error.code.as_str().into(),
                                    message: error.text(),
                                })?;
                            let reference = crate::presets::PresetRef::Custom(uuid);
                            let current = crate::presets::get_for(
                                conn,
                                owner,
                                &reference,
                                crate::presets::PresetPurpose::Instructions,
                            )
                            .await?;
                            let legacy_read_safe =
                                crate::session_tools::settings_change::preset_legacy_read_safe(
                                    &current,
                                );
                            let current_text = current.text.unwrap_or_default();
                            let revision = current.summary.revision.unwrap_or(1);
                            let binding =
                                crate::session_tools::settings_change::preset_evidence_binding(
                                    conn,
                                    owner,
                                    conversation,
                                    uuid,
                                    &current.summary.title,
                                    &current_text,
                                    revision,
                                )
                                .await?;
                            let role_fingerprint = role.rights_fingerprint(owner, conversation);
                            let legacy_safe =
                                legacy_read_safe
                                    && serde_json::to_vec(&serde_json::json!({
                                        "id": uuid,
                                        "title": &title,
                                        "description": &description,
                                        "text": &text,
                                        "base_revision": base_revision,
                                    }))
                                    .is_ok_and(|bytes| {
                                        bytes.len()
                                            <= canterlot_proto::limits::MAX_AGENT_CALL_BYTES
                                                .saturating_sub(256)
                                    });
                            crate::session_tools::settings_evidence::authorize_replacement(
                                conn,
                                &caller,
                                &role_fingerprint,
                                &read_proof,
                                &binding,
                                legacy_safe,
                            )
                            .await
                            .map_err(|error| SaveUpdateError::Agent {
                                code: error.code.as_str().into(),
                                message: error.text(),
                            })?;
                            let updated = crate::presets::update_in_tx(
                                conn,
                                owner,
                                uuid,
                                crate::presets::PresetPatch {
                                    title: Some(title),
                                    description,
                                    text: Some(text),
                                    base_revision,
                                },
                                actor,
                                caller.call_id,
                                crate::presets::PresetPurpose::Instructions,
                            )
                            .await;
                            crate::presets::without_text(updated).map_err(SaveUpdateError::from)
                        })
                    },
                )
                .await;
                let preset = match outcome {
                    Ok(outcome) => outcome.value,
                    Err(SaveUpdateError::Preset(error)) => return preset_error(error),
                    Err(SaveUpdateError::Agent { code, message }) => {
                        return Ok(err(&code, message));
                    }
                };
                return Ok(ok(serde_json::json!({
                    "id": preset.summary.id,
                    "revision": preset.summary.revision,
                })));
            }
            _ => {
                return Ok(err(
                    "preset_builtin",
                    "Встроенный пресет нельзя изменить или удалить".into(),
                ));
            }
        }
    }
    if args.base_revision.is_some() {
        return Ok(err("invalid_arguments", "Некорректный вызов".into()));
    }
    let preset = match crate::presets::create(
        pool,
        owner,
        &key,
        crate::presets::NewPreset {
            title: args.title,
            description: args.description,
            text: args.text,
            purpose: crate::presets::PresetPurpose::Instructions,
        },
        actor,
        *call_id,
    )
    .await
    {
        Ok(preset) => preset,
        Err(error) => return preset_error(error),
    };
    Ok(ok(serde_json::json!({
        "id": preset.summary.id,
        "revision": preset.summary.revision,
    })))
}

async fn apply(
    pool: &sqlx::PgPool,
    owner: Uuid,
    conversation: Uuid,
    call_id: &Uuid,
    arguments: serde_json::Value,
) -> Result<AgentCallResponse, Status> {
    let args: ApplyArgs = match serde_json::from_value(arguments) {
        Ok(args) => args,
        Err(_) => return Ok(err("invalid_arguments", "Некорректный вызов".into())),
    };
    // Пресет owner включает память владельца: делегату её не дают.
    if args.id == crate::presets::BUILTIN_OWNER_ID
        && caller_session(pool, conversation).await?.delegated
    {
        return Ok(err(
            "preset_not_allowed",
            "Делегированной сессии пресет owner недоступен".into(),
        ));
    }
    // Ссылка проверяется сменой настроек; висячая смена видна в PWA.
    let key = format!("agent:{call_id}");
    if let Err(error) = crate::conversations::change_settings(
        pool,
        owner,
        conversation,
        &key,
        crate::conversations::SettingsPatch {
            model: None,
            effort: None,
            permission_mode: None,
            instruction_profile: Some(args.id.clone()),
        },
        *call_id,
    )
    .await
    {
        use crate::conversations::SettingsError as E;
        return Ok(match error {
            E::PresetUnknown => err("profile_unknown", "Пресет инструкций не найден".into()),
            E::MidsessionUnsupported => err(
                "settings_midsession_unsupported",
                "Смена настроек во время исполнения не поддерживается".into(),
            ),
            E::NamedConversation => err(
                "named_conversation",
                "Сессия привязана к именованному профилю OpenCode Go".into(),
            ),
            E::CapabilityMissing => {
                err("capability_missing", "Требуется обновление воркера".into())
            }
            E::IdempotencyConflict => err(
                "idempotency_conflict",
                "Ключ идемпотентности уже использован с другим запросом".into(),
            ),
            E::CodexSandboxUnavailable => err(
                "codex_sandbox_unavailable",
                "Песочница Codex недоступна на этой машине: смените режим сессии".into(),
            ),
            E::NotFound
            | E::ModelUnknown
            | E::ModelNotInCatalog { .. }
            | E::EffortNotAllowed
            | E::PermissionModeUnknown => {
                return Err(Status::internal("settings apply failed"));
            }
            E::Db(_) => return Err(Status::internal("database")),
        });
    }
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| Status::internal("database"))?;
    let reference = match crate::presets::PresetRef::parse(&args.id) {
        Ok(reference) => reference,
        Err(_) => return Ok(err("profile_unknown", "Пресет инструкций не найден".into())),
    };
    let revision = match reference {
        crate::presets::PresetRef::Custom(id) => {
            let current: Option<i64> = sqlx::query_scalar(
                "select revision from instruction_presets
                 where owner_id = $1 and id = $2 and deleted_at is null",
            )
            .bind(owner)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|_| Status::internal("database"))?;
            current
        }
        _ => None,
    };
    Ok(ok(serde_json::json!({
        "id": args.id,
        "revision": revision,
        "applies": "next_turn",
    })))
}
