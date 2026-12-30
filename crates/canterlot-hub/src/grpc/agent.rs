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
        return Ok(err("too_large", "Превышен допустимый размер данных".into()));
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
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| Status::internal("database"))?;
    let mut summaries = crate::presets::list(&mut conn, owner)
        .await
        .map_err(|_| Status::internal("database"))?;
    hide_foreign_authors(&mut conn, conversation, summaries.iter_mut()).await?;
    let (applied, pending) = applied_and_pending(&mut conn, owner, conversation).await?;
    if let Some(id) = args.id {
        let reference = match crate::presets::PresetRef::parse(&id) {
            Ok(reference) => reference,
            Err(_) => return Ok(err("preset_not_found", "Пресет не найден".into())),
        };
        let mut preset = match crate::presets::get(&mut conn, owner, &reference).await {
            Ok(preset) => preset,
            Err(error) => return preset_error(error),
        };
        hide_foreign_authors(&mut conn, conversation, [&mut preset.summary]).await?;
        let mut read_proof = None;
        if let crate::presets::PresetRef::Custom(preset_id) = reference
            && let Some(text) = preset.text.as_deref()
        {
            let caller = crate::session_tools::Caller {
                owner_id: owner,
                conversation_id: conversation,
                execution_id,
                machine_id,
                call_id: Uuid::nil(),
            };
            let revision = preset.summary.revision.unwrap_or(1);
            let binding = crate::session_tools::settings_change::preset_evidence_binding(
                &mut conn,
                owner,
                conversation,
                preset_id,
                &preset.summary.title,
                text,
                revision,
            )
            .await
            .map_err(|_| Status::internal("database"))?;
            let role = crate::session_tools::owner_settings::current_role(&mut conn, &caller)
                .await
                .map_err(|_| Status::internal("database"))?;
            let role_fingerprint = role.rights_fingerprint(owner, conversation);
            let token = crate::session_tools::settings_evidence::issue_read_proof(
                &mut conn,
                &caller,
                &role_fingerprint,
                &binding,
            )
            .await
            .map_err(|_| Status::internal("database"))?;
            read_proof = Some(token);
        }
        return Ok(ok(serde_json::json!({
            "presets": summaries,
            "applied": applied,
            "pending": pending,
            "preset": preset,
            "read_proof": read_proof,
        })));
    }
    Ok(ok(serde_json::json!({
        "presets": summaries,
        "applied": applied,
        "pending": pending,
    })))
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
                                    &mut *conn, &caller,
                                )
                                .await
                                .map_err(|error| SaveUpdateError::Agent {
                                    code: error.code.as_str().into(),
                                    message: error.text(),
                                })?;
                            let reference = crate::presets::PresetRef::Custom(uuid);
                            let current = crate::presets::get_for(
                                &mut *conn,
                                owner,
                                &reference,
                                crate::presets::PresetPurpose::Instructions,
                            )
                            .await?;
                            let current_text = current.text.unwrap_or_default();
                            let revision = current.summary.revision.unwrap_or(1);
                            let binding =
                                crate::session_tools::settings_change::preset_evidence_binding(
                                    &mut *conn,
                                    owner,
                                    conversation,
                                    uuid,
                                    &current.summary.title,
                                    &current_text,
                                    revision,
                                )
                                .await?;
                            let role_fingerprint = role.rights_fingerprint(owner, conversation);
                            let legacy_safe = current_text.len() + 2048
                                <= crate::session_tools::owner_settings::MAX_SETTINGS_PAGE_BYTES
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
                                &mut *conn,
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
