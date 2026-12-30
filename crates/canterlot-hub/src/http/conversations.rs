use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, invalid_field},
    extract::{ApiJson, ApiPath, ApiQuery},
};
use crate::branches::{self, BranchFrom, BranchPreview};
use crate::conversations::{
    self, Attributes, ConversationDetail, Created, CrunchSetting, ListCursor, ListFilter, ListPage,
    ListQuery, NewConversation, NotificationsMuteBody, RouteChoice, RouteSettings, SnoozeBody,
};
use crate::rewinds::{self, CreateRewind, RewindDetail, RewindPreview};
use crate::session_tools::routing;
use axum::{Json, extract::State, http::StatusCode};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(create, list))
        .routes(routes!(get, update, remove))
        .routes(routes!(create_side, remove_side))
        .routes(routes!(branch_preview))
        .routes(routes!(rewind_preview))
        .routes(routes!(rewind_create))
        .routes(routes!(rewind_detail))
        .routes(routes!(rewind_undo))
        .routes(routes!(dismiss_routine_report))
        .routes(routes!(restore))
        .routes(routes!(purge_trash))
        .routes(routes!(set_groups))
        .routes(routes!(pin_in_group, unpin_in_group))
        .routes(routes!(set_crunch))
        .routes(routes!(set_snooze))
        .routes(routes!(clear_snooze))
        .routes(routes!(set_notifications_muted))
        .routes(routes!(read))
        .routes(routes!(decision))
        .routes(routes!(interrupt))
        .routes(routes!(hung_episode))
        .routes(routes!(hung_interrupt))
        .routes(routes!(hung_steer))
        .routes(routes!(usage))
        .routes(routes!(owner_inputs))
        .routes(routes!(compact))
        .routes(routes!(goal))
        .routes(routes!(stop))
        .routes(routes!(continue_queue))
        .routes(routes!(resolve_owner_lost))
        .routes(routes!(cancel_input))
        .routes(routes!(send_now))
        .routes(routes!(edit_input))
        .routes(routes!(settings))
        .routes(routes!(submit))
        .routes(routes!(start_execution))
        .routes(routes!(resume))
}
/// Удалённый разговор отвечает своим кодом: клиент не ждёт его возвращения и не отправляет ввод.
pub(super) async fn deleted_or<T>(
    s: &AppState,
    owner: Uuid,
    id: Uuid,
    result: Result<T, ApiError>,
) -> Result<T, ApiError> {
    match result {
        Err(error)
            if error.code == ErrorCode::NotFound
                && (crate::deletion::tombstoned(&s.pool, owner, id).await?
                    || crate::deletion::trashed(&s.pool, owner, id).await?) =>
        {
            Err(ApiError::new(ErrorCode::ConversationDeleted))
        }
        other => other,
    }
}

/// Живой сеанс без `instructions_v1` запустил бы не-владельческий пресет как «Как у
/// владельца»; без сеанса проверку повторяет outbox перед отправкой старта.
async fn require_instructions_capability(
    s: &AppState,
    owner: Uuid,
    id: Uuid,
) -> Result<(), ApiError> {
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "select machine_id, instruction_profile from conversations where id=$1 and owner_id=$2",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&s.pool)
    .await?;
    if let Some((machine, profile)) = row
        && profile != "owner"
        && s.registry.session_info(machine).is_some()
        && !s
            .registry
            .has_capability(machine, crate::session::CAPABILITY_INSTRUCTIONS_V1)
    {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    Ok(())
}

/// Вход провайдера модели потерян: старт или продолжение такой сессии отказывают, как
/// явный запуск делегата. Пометка снимается только новым отчётом воркера.
async fn require_model_auth(s: &AppState, owner: Uuid, id: Uuid) -> Result<(), ApiError> {
    let row: Option<(Uuid, String, String)> = sqlx::query_as(
        "select machine_id, harness, model from conversations where id=$1 and owner_id=$2",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&s.pool)
    .await?;
    if let Some((machine, harness, model)) = row
        && crate::opencode_login::model_auth_required(&s.pool, machine, &harness, &model).await?
    {
        return Err(ApiError::new(ErrorCode::HarnessAuthRequired));
    }
    Ok(())
}

#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResumeBody {
    #[serde(default)]
    continue_queue: bool,
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/executions",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=201,description="Исполнение создано",body=crate::executions::StartedExecution)))]
async fn start_execution(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<(StatusCode, Json<crate::executions::StartedExecution>), ApiError> {
    let named = crate::go_owner::is_named(&s.pool, id).await?;
    if named && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    require_instructions_capability(&s, o.owner_id, id).await?;
    let value = if named {
        crate::go_owner::start_or_resume_owner(
            &s.pool,
            o.owner_id,
            id,
            &key,
            false,
            false,
            &crate::go_owner::OwnerCallContext {
                correlation_id: c,
                limits: &s.limits,
                registry: &s.registry,
            },
        )
        .await
        .map_err(ApiError::from)
    } else {
        require_model_auth(&s, o.owner_id, id).await?;
        crate::executions::start_with_key(
            &s.pool,
            o.owner_id,
            id,
            &key,
            (false, false),
            c,
            #[cfg(feature = "fault-injection")]
            &s.scheduler.faults,
        )
        .await
        .map_err(ApiError::from)
    };
    let value = deleted_or(&s, o.owner_id, id, value).await?;
    s.dispatcher.trigger(id);
    Ok((StatusCode::CREATED, Json(value)))
}
#[utoipa::path(post,path="/api/v1/conversations/{id}/resume",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=ResumeBody,responses((status=201,description="Исполнение возобновлено",body=crate::executions::StartedExecution)))]
async fn resume(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<ResumeBody>,
) -> Result<(StatusCode, Json<crate::executions::StartedExecution>), ApiError> {
    if let Some(owned) =
        crate::go_native_approval::lifecycle::native_owner_access(&s.pool, o.owner_id, id).await?
    {
        if !owned {
            return deleted_or(&s, o.owner_id, id, Err(ApiError::new(ErrorCode::NotFound))).await;
        }
        require_instructions_capability(&s, o.owner_id, id).await?;
        let result =
            super::go_native_start::resume(s.clone(), o.owner_id, id, key, body.continue_queue, c)
                .await;
        let started = deleted_or(&s, o.owner_id, id, result).await?;
        return Ok((StatusCode::CREATED, Json(started)));
    }
    let named = crate::go_owner::is_named(&s.pool, id).await?;
    if named && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    require_instructions_capability(&s, o.owner_id, id).await?;
    let value = if named {
        crate::go_owner::start_or_resume_owner(
            &s.pool,
            o.owner_id,
            id,
            &key,
            true,
            body.continue_queue,
            &crate::go_owner::OwnerCallContext {
                correlation_id: c,
                limits: &s.limits,
                registry: &s.registry,
            },
        )
        .await
        .map_err(ApiError::from)
    } else {
        require_model_auth(&s, o.owner_id, id).await?;
        crate::executions::start_with_key(
            &s.pool,
            o.owner_id,
            id,
            &key,
            (true, body.continue_queue),
            c,
            #[cfg(feature = "fault-injection")]
            &s.scheduler.faults,
        )
        .await
        .map_err(ApiError::from)
    };
    let value = deleted_or(&s, o.owner_id, id, value).await?;
    s.dispatcher.trigger(id);
    Ok((StatusCode::CREATED, Json(value)))
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitBody {
    content: Vec<crate::delivery::ContentBlock>,
    #[serde(default)]
    attachment_ids: Vec<Uuid>,
    retry_of: Option<Uuid>,
    /// Устройство, отправившее текст из композера: свой `draft_changed` оно игнорирует.
    #[serde(default)]
    device_id: Option<String>,
    /// Необязательное намерение подписки Go: у именованного чата должно совпасть с закреплённым.
    go_intent: Option<crate::go_intent::GoIntentInput>,
}
#[utoipa::path(post,path="/api/v1/conversations/{id}/inputs",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=SubmitBody,responses((status=201,description="Сообщение в очереди",body=crate::delivery::SubmittedInput)))]
async fn submit(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<SubmitBody>,
) -> Result<(StatusCode, Json<crate::delivery::SubmittedInput>), ApiError> {
    let request = conversations::SubmitMessage {
        owner_id: o.owner_id,
        conversation_id: id,
        key,
        content: body.content,
        attachment_ids: body.attachment_ids,
        retry_of: body.retry_of,
        received_at: chrono::Utc::now(),
    };
    if let Some(owned) =
        crate::go_native_approval::lifecycle::native_owner_access(&s.pool, o.owner_id, id).await?
    {
        if !owned {
            return deleted_or(&s, o.owner_id, id, Err(ApiError::new(ErrorCode::NotFound))).await;
        }
        use crate::go_native_approval::lifecycle::owner_input;

        let result = Box::pin(owner_input::submit(
            owner_input::Context {
                pool: s.pool.clone(),
                registry: s.registry.clone(),
                limits: s.limits.clone(),
                release: s.release,
                restore: s.installation.restore_generation,
                shutdown: s.shutdown.clone(),
            },
            request,
            c,
            body.device_id,
            body.go_intent,
        ))
        .await
        .map_err(ApiError::from);
        let result = deleted_or(&s, o.owner_id, id, result).await?;
        return Ok((StatusCode::CREATED, Json(result)));
    }
    let named = crate::go_owner::is_named(&s.pool, id).await?;
    if named && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let result = if named {
        crate::go_owner::submit_owner_message(
            &s.pool,
            request,
            c,
            body.device_id,
            body.go_intent,
            &s.limits,
            &s.registry,
        )
        .await
        .map_err(ApiError::from)
    } else {
        if body.go_intent.is_some() {
            return Err(invalid_field("go_intent"));
        }
        conversations::submit_message_with_device(&s.pool, request, c, body.device_id)
            .await
            .map_err(ApiError::from)
    };
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok((StatusCode::CREATED, Json(result)))
}
#[utoipa::path(patch,path="/api/v1/conversations/{id}/settings",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=conversations::SettingsPatch,responses((status=200,description="Настройки изменены",body=conversations::SettingsView)))]
async fn settings(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(patch): ApiJson<conversations::SettingsPatch>,
) -> Result<Json<conversations::SettingsView>, ApiError> {
    if crate::go_owner::is_named(&s.pool, id).await? && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let result = crate::go_owner::change_owner_settings(
        &s.pool,
        o.owner_id,
        id,
        &key,
        patch,
        &crate::go_owner::OwnerCallContext {
            correlation_id: c,
            limits: &s.limits,
            registry: &s.registry,
        },
    )
    .await
    .map_err(ApiError::from);
    let view = deleted_or(&s, o.owner_id, id, result).await?;
    // Сверка удержаний при смене модели могла освободить очередь: сигнал выдаче.
    s.dispatcher.trigger(id);
    Ok(Json(view))
}
#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StopBody {
    #[serde(default)]
    force: bool,
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/interrupt",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Остановка запрошена",body=crate::delivery::control::StopOutcome)))]
async fn interrupt(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::StopOutcome>, ApiError> {
    let result = crate::delivery::control::request_stop(&s.pool, o.owner_id, id, &key, c)
        .await
        .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/hung-episodes/{episode_id}",tag="conversations",params(("id"=Uuid,Path),("episode_id"=Uuid,Path)),responses((status=200,description="Состояние карточки «Ход завис»: open или причина закрытия",body=crate::rescue::EpisodeView)))]
async fn hung_episode(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, episode_id)): ApiPath<(Uuid, Uuid)>,
) -> Result<Json<crate::rescue::EpisodeView>, ApiError> {
    crate::rescue::episode_state(&s.pool, o.owner_id, id, episode_id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/hung-episodes/{episode_id}/interrupt",tag="conversations",params(("id"=Uuid,Path),("episode_id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Зависший ход прерван",body=crate::delivery::control::StopOutcome),(status=409,description="Карточка закрыта, причина hung_episode_resolved",body=super::error::ErrorEnvelope)))]
async fn hung_interrupt(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, episode_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::StopOutcome>, ApiError> {
    let machine: Option<Uuid> =
        sqlx::query_scalar("select machine_id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let guarded = machine.is_some_and(|machine| {
        s.registry
            .capabilities(machine)
            .iter()
            .any(|capability| capability == crate::session::CAPABILITY_GUARDED_INTERRUPT_V1)
    });
    let result =
        crate::rescue::owner_interrupt(&s.pool, o.owner_id, id, episode_id, &key, c, guarded)
            .await
            .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/hung-episodes/{episode_id}/steer",tag="conversations",params(("id"=Uuid,Path),("episode_id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Ожидающий ввод влит в зависший ход",body=crate::delivery::control::SendNowOutcome),(status=409,description="Карточка закрыта, причина hung_episode_resolved",body=super::error::ErrorEnvelope)))]
async fn hung_steer(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, episode_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::SendNowOutcome>, ApiError> {
    let machine: Option<Uuid> =
        sqlx::query_scalar("select machine_id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let capabilities = machine
        .map(|machine| s.registry.capabilities(machine))
        .unwrap_or_default();
    let result =
        crate::rescue::owner_steer(&s.pool, o.owner_id, id, episode_id, &key, c, capabilities)
            .await
            .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/usage",tag="conversations",params(("id"=Uuid,Path)),responses((status=200,description="Токены за сессию и её делегатов",body=crate::session_usage::SessionUsageView)))]
async fn usage(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<crate::session_usage::SessionUsageView>, ApiError> {
    let result = crate::session_usage::for_conversation(&s.pool, o.owner_id, id)
        .await
        .map_err(ApiError::from);
    let view = deleted_or(
        &s,
        o.owner_id,
        id,
        result.and_then(|view| view.ok_or_else(|| ApiError::new(ErrorCode::NotFound))),
    )
    .await?;
    Ok(Json(view))
}

#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct OwnerInputsParams {
    pub before: Option<String>,
    pub limit: Option<i64>,
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/inputs",tag="conversations",params(("id"=Uuid,Path),OwnerInputsParams),responses((status=200,description="Сообщения владельца в порядке ленты",body=crate::history::OwnerInputsPage)))]
async fn owner_inputs(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<OwnerInputsParams>,
) -> Result<Json<crate::history::OwnerInputsPage>, ApiError> {
    let limit = p.limit.unwrap_or(500);
    if !(1..=2000).contains(&limit) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let before = p
        .before
        .as_deref()
        .map(super::history::history_key)
        .transpose()?;
    let result = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            crate::history::owner_inputs(&mut *conn, o.owner_id, id, before, limit).await
        })
    })
    .await?;
    let page = result.ok_or_else(|| ApiError::new(ErrorCode::NotFound))?;
    Ok(Json(page))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/compact",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Сжатие контекста запрошено",body=crate::delivery::control::CompactOutcome),(status=409,description="Конфликт состояния, причина в details.reason",body=super::error::ErrorEnvelope)))]
async fn compact(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::CompactOutcome>, ApiError> {
    let result = if s.release.go_native_execution() {
        crate::go_native_approval::compact::request(&s, o.owner_id, id, &key, c).await
    } else {
        crate::delivery::control::request_compaction(&s.pool, o.owner_id, id, &key, c).await
    }
    .map_err(ApiError::from);
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/stop",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=StopBody,responses((status=200,description="Остановка исполнения запрошена",body=crate::delivery::control::StopExecutionOutcome)))]
async fn stop(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<StopBody>,
) -> Result<Json<crate::delivery::control::StopExecutionOutcome>, ApiError> {
    let result = crate::delivery::control::request_stop_execution(
        &s.pool, o.owner_id, id, body.force, &key, c,
    )
    .await
    .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/resolve-owner-lost",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Решение по потерянному исполнению передано машине",body=crate::delivery::control::ResolveOwnerLostOutcome)))]
async fn resolve_owner_lost(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
) -> Result<Json<crate::delivery::control::ResolveOwnerLostOutcome>, ApiError> {
    let result =
        crate::delivery::control::request_resolve_owner_lost(&s.pool, o.owner_id, id, &key).await?;
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/queue/continue",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Очередь продолжена",body=crate::delivery::control::ContinueOutcome)))]
async fn continue_queue(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::ContinueOutcome>, ApiError> {
    let result = crate::delivery::control::continue_queue(&s.pool, o.owner_id, id, &key, c).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/inputs/{id}/cancel",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Отмена запрошена",body=crate::delivery::control::CancelOutcome),(status=409,description="Конфликт состояния, причина в details.reason",body=super::error::ErrorEnvelope)))]
async fn cancel_input(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::CancelOutcome>, ApiError> {
    let conversation: Option<Uuid> =
        sqlx::query_scalar("select conversation_id from inputs where id=$1 and owner_id=$2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let result = crate::delivery::control::cancel_input(&s.pool, o.owner_id, id, &key, c).await?;
    if let Some(id) = conversation {
        s.dispatcher.trigger(id);
    }
    Ok(Json(result))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/inputs/{input_id}/send-now",tag="conversations",params(("id"=Uuid,Path),("input_id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Ожидающий ввод влит в идущий ход",body=crate::delivery::control::SendNowOutcome),(status=409,description="Конфликт состояния, причина в details.reason; codex_sandbox_unavailable — переключение в read_only нечем применить",body=super::error::ErrorEnvelope)))]
async fn send_now(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, input_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<crate::delivery::control::SendNowOutcome>, ApiError> {
    let machine_id: Option<Uuid> =
        sqlx::query_scalar("select machine_id from conversations where id = $1 and owner_id = $2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let capabilities = machine_id.map(|machine| s.registry.capabilities(machine));
    let named = crate::go_owner::is_named(&s.pool, id).await?;
    if named && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let result = if named {
        crate::go_owner::request_send_now_named(
            &s.pool,
            o.owner_id,
            id,
            input_id,
            &key,
            &capabilities.unwrap_or_default(),
            &crate::go_owner::OwnerCallContext {
                correlation_id: c,
                limits: &s.limits,
                registry: &s.registry,
            },
        )
        .await
        .map_err(ApiError::from)
    } else {
        crate::delivery::control::request_send_now(
            &s.pool,
            o.owner_id,
            id,
            input_id,
            &key,
            c,
            &capabilities.unwrap_or_default(),
        )
        .await
        .map_err(ApiError::from)
    };
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalBody {
    /// `set`, `clear`, `pause` или `resume`.
    pub action: String,
    /// Обязательно только для `set`.
    pub objective: Option<String>,
    pub token_budget: Option<i64>,
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/goal",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=GoalBody,responses((status=200,description="Команда управления целью принята",body=crate::delivery::control::GoalOutcome),(status=409,description="Конфликт состояния или отсутствует возможность, причина в details.reason",body=super::error::ErrorEnvelope)))]
async fn goal(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<GoalBody>,
) -> Result<Json<crate::delivery::control::GoalOutcome>, ApiError> {
    let action = canterlot_proto::goals::GoalAction::parse(&body.action)
        .ok_or_else(|| ApiError::new(ErrorCode::InvalidRequest))?;
    let machine_id: Option<Uuid> =
        sqlx::query_scalar("select machine_id from conversations where id = $1 and owner_id = $2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let capabilities = machine_id.map(|machine| s.registry.capabilities(machine));
    let result = crate::delivery::control::request_goal(
        &s.pool,
        o.owner_id,
        id,
        action,
        body.objective.as_deref(),
        body.token_budget,
        &key,
        c,
        &capabilities.unwrap_or_default(),
    )
    .await
    .map_err(ApiError::from);
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EditInputBody {
    text: String,
    #[serde(default)]
    attachment_ids: Vec<Uuid>,
    expected_revision: i64,
}

#[utoipa::path(patch,path="/api/v1/conversations/{id}/inputs/{input_id}",tag="conversations",params(("id"=Uuid,Path),("input_id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=EditInputBody,responses((status=200,description="Ожидающий ввод исправлен",body=crate::delivery::control::EditInputOutcome),(status=409,description="Конфликт состояния, причина в details.reason",body=super::error::ErrorEnvelope)))]
async fn edit_input(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, input_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<EditInputBody>,
) -> Result<Json<crate::delivery::control::EditInputOutcome>, ApiError> {
    let result = crate::delivery::control::request_edit_input(
        &s.pool,
        crate::delivery::control::EditInput {
            owner_id: o.owner_id,
            conversation_id: id,
            input_id,
            text: body.text,
            attachment_ids: body.attachment_ids,
            expected_revision: body.expected_revision,
            idempotency_key: key,
            correlation_id: c,
        },
    )
    .await
    .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    // Сокращённый ввод мог держать очередь удержанием приставки отката.
    s.dispatcher.trigger(id);
    Ok(Json(result))
}
#[derive(Clone, PartialEq, Eq, Deserialize, serde::Serialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionBody {
    Permission {
        behavior: DecisionBehavior,
        message: Option<String>,
    },
    Question {
        answers: std::collections::BTreeMap<String, DecisionAnswer>,
    },
}

impl std::fmt::Debug for DecisionBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecisionBody([REDACTED])")
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, serde::Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DecisionBehavior {
    Allow,
    Deny,
}

#[derive(Clone, PartialEq, Eq, Deserialize, serde::Serialize, ToSchema)]
#[serde(untagged)]
pub enum DecisionAnswer {
    Single(String),
    Multiple(Vec<String>),
}

impl From<DecisionBody> for canterlot_proto::requests::DecisionPayload {
    fn from(body: DecisionBody) -> Self {
        use canterlot_proto::requests::{AnswerValue, PermissionBehavior};
        match body {
            DecisionBody::Permission { behavior, message } => Self::Permission {
                behavior: match behavior {
                    DecisionBehavior::Allow => PermissionBehavior::Allow,
                    DecisionBehavior::Deny => PermissionBehavior::Deny,
                },
                message,
            },
            DecisionBody::Question { answers } => Self::Question {
                answers: answers
                    .into_iter()
                    .map(|(id, answer)| {
                        (
                            id,
                            match answer {
                                DecisionAnswer::Single(value) => AnswerValue::Single(value),
                                DecisionAnswer::Multiple(values) => AnswerValue::Multiple(values),
                            },
                        )
                    })
                    .collect(),
            },
        }
    }
}

#[derive(Deserialize, serde::Serialize, ToSchema)]
pub struct DecisionOutcomeView {
    pub request_id: Uuid,
    pub winner_decision_id: Uuid,
    #[schema(pattern = "^decision_saved$")]
    pub state: String,
    pub decision: DecisionBody,
}

fn invalid_decision(question_id: Option<&str>) -> ApiError {
    ApiError::new(ErrorCode::DecisionInvalid).with_details(super::error::ErrorDetails {
        question_id: question_id.map(str::to_owned),
        ..Default::default()
    })
}

fn validate_decision(
    row: &crate::requests::RequestRow,
    decision: &DecisionBody,
) -> Result<(), ApiError> {
    use crate::requests::RequestKind;
    match (row.kind, decision) {
        // jsonb не принимает \u0000: без проверки решение падало бы в 500.
        (
            RequestKind::Permission
            | RequestKind::SpawnApproval
            | RequestKind::SettingsChange
            | RequestKind::CloudWindow
            | RequestKind::ReleaseChange,
            DecisionBody::Permission { message, .. },
        ) if message.as_deref().is_some_and(|text| text.contains('\0')) => {
            Err(invalid_decision(None))
        }
        (
            RequestKind::Permission
            | RequestKind::SpawnApproval
            | RequestKind::SettingsChange
            | RequestKind::CloudWindow
            | RequestKind::ReleaseChange,
            DecisionBody::Permission { .. },
        ) => Ok(()),
        (RequestKind::Question, DecisionBody::Question { answers }) => {
            let questions = row
                .request_payload
                .get("questions")
                .and_then(serde_json::Value::as_array)
                .filter(|q| (1..=4).contains(&q.len()))
                .ok_or_else(|| invalid_decision(None))?;
            let mut ids = std::collections::BTreeSet::new();
            for question in questions {
                let id = question
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| invalid_decision(None))?;
                if !ids.insert(id) {
                    return Err(invalid_decision(Some(id)));
                }
                let answer = answers.get(id).ok_or_else(|| invalid_decision(Some(id)))?;
                let multi = ["multiSelect", "multi_select"]
                    .iter()
                    .any(|key| question.get(key) == Some(&serde_json::Value::Bool(true)));
                let custom = ["allow_custom", "isOther", "is_other"]
                    .iter()
                    .any(|key| question.get(key) == Some(&serde_json::Value::Bool(true)));
                let values = match answer {
                    DecisionAnswer::Single(value) if !multi => std::slice::from_ref(value),
                    DecisionAnswer::Multiple(values) if multi && !values.is_empty() => {
                        values.as_slice()
                    }
                    _ => return Err(invalid_decision(Some(id))),
                };
                let mut selected = std::collections::BTreeSet::new();
                for value in values {
                    let known = question
                        .get("options")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|options| {
                            options.iter().any(|option| {
                                option.get("label").and_then(serde_json::Value::as_str)
                                    == Some(value.as_str())
                            })
                        });
                    if value.is_empty()
                        || value.contains('\0')
                        || !selected.insert(value)
                        || (!known && !custom)
                    {
                        return Err(invalid_decision(Some(id)));
                    }
                }
            }
            if let Some(id) = answers.keys().find(|id| !ids.contains(id.as_str())) {
                return Err(invalid_decision(Some(id)));
            }
            Ok(())
        }
        _ => Err(invalid_decision(None)),
    }
}

#[utoipa::path(
    post, path="/api/v1/conversations/{id}/requests/{request_id}/decision", tag="conversations",
    params(("id"=Uuid,Path),("request_id"=Uuid,Path),("Idempotency-Key"=String,Header),("X-Canterlot-Client"=String,Header,description="1")),
    request_body=DecisionBody,
    responses(
        (status=200,description="Решение сохранено; повтор возвращает первый ответ",body=DecisionOutcomeView),
        (status=400,description="Некорректный запрос",body=super::error::ErrorEnvelope),
        (status=404,description="Запрос или сессия не найдены",body=super::error::ErrorEnvelope),
        (status=409,description="decision_conflict, request_not_open или idempotency_conflict",body=super::error::ErrorEnvelope),
        (status=422,description="decision_invalid: ответ не подходит к контракту",body=super::error::ErrorEnvelope)
    )
)]
async fn decision(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, request_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<DecisionBody>,
) -> Result<Json<DecisionOutcomeView>, ApiError> {
    use crate::{
        idempotency,
        requests::{
            self, DecisionResult, RequestDomainError, RequestKind, RequestRow, RequestState,
        },
    };
    use sha2::{Digest, Sha256};

    let operation = "request_decision";
    let hash = idempotency::request_hash(operation, &(id, request_id, &body));
    let consent_limits = s.limits.clone();
    let consent_cloud = s.cloud.is_some();
    let consent_config = s.session_tools.clone();
    let consent_registry = s.registry.clone();
    let consent_gate =
        s.release.go_native_execution() && consent_registry.schedule_release.go_native_execution();
    let consent_direct_poll = s.release.go_direct_poll();
    let consent_restore = s.installation.restore_generation;
    let settings_allow = matches!(
        &body,
        DecisionBody::Permission {
            behavior: DecisionBehavior::Allow,
            ..
        }
    );
    // Пустой повтор тоже фиксируется: записей нет, блокировка снята в конце.
    let (view, trigger) = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            let mut lock = Sha256::new();
            lock.update(b"canterlot:idempotency:");
            lock.update(o.owner_id.as_bytes());
            lock.update(key.as_bytes());
            let lock_id = i64::from_be_bytes(lock.finalize()[..8].try_into().expect("eight bytes"));
            sqlx::query("select pg_advisory_xact_lock($1)")
                .bind(lock_id)
                .execute(&mut *conn)
                .await?;
            let mut prelocked_schedule = None;
            if settings_allow
                && let Some((kind, schedule_id)) =
                    crate::session_tools::settings_change::settings_request_lock_target(
                        &mut *conn,
                        o.owner_id,
                        id,
                        request_id,
                    )
                    .await?
                && kind == "settings_change"
            {
                if let Some(schedule_id) = schedule_id {
                    crate::session_tools::settings_change::lock_schedule_row_in_tx(
                        &mut *conn,
                        o.owner_id,
                        schedule_id,
                    )
                    .await?;
                    prelocked_schedule = Some(schedule_id);
                }
                crate::conversations::lock_owner(&mut *conn, o.owner_id).await?;
            }
            // Пакет SJ держит очередь с первой записи: без неё решение встретило бы его
            // на строке запроса и счётчике событий в обратном порядке.
            sqlx::query(
                "select q.conversation_id from queue_state q
                 join conversations c on c.id = q.conversation_id
                 where c.id=$1 and c.owner_id=$2 for update of q",
            )
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
            let owned: Option<Option<DateTime<Utc>>> = sqlx::query_scalar(
                "select trashed_at from conversations where id=$1 and owner_id=$2 for no key update",
            )
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
            if owned.is_none_or(|trashed_at| trashed_at.is_some()) {
                return Err(ApiError::new(ErrorCode::NotFound));
            }
            match idempotency::lookup(&mut *conn, o.owner_id, &key, operation, &hash).await? {
                idempotency::Begin::Replay(value) => {
                    let view = serde_json::from_value(value)
                        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
                    return Ok((view, false));
                }
                idempotency::Begin::Conflict => {
                    return Err(ApiError::new(ErrorCode::IdempotencyConflict));
                }
                idempotency::Begin::New => {}
            }
            let row: RequestRow = sqlx::query_as(
                "select * from requests where id=$1 and conversation_id=$2 for update",
            )
            .bind(request_id)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| ApiError::new(ErrorCode::NotFound))?;
            if settings_allow
                && row.kind == RequestKind::SettingsChange
                && crate::session_tools::settings_change::schedule_lock_target_from_payload(
                    &row.request_payload,
                ) != prelocked_schedule
            {
                return Err(ApiError::new(ErrorCode::DecisionConflict));
            }
            if row.state == RequestState::Open {
                validate_decision(&row, &body)?;
            }
            let decision = body.into();
            if row.state == RequestState::Open
                && row.kind == RequestKind::SettingsChange
                && matches!(
                    &decision,
                    canterlot_proto::requests::DecisionPayload::Permission {
                        behavior: canterlot_proto::requests::PermissionBehavior::Allow,
                        ..
                    }
                )
            {
                let runtime = crate::session_tools::settings_change::BindingRuntime::new(
                    &consent_limits,
                    consent_cloud,
                    &consent_config,
                );
                match crate::session_tools::settings_change::consent_check_in_tx(
                    conn,
                    o.owner_id,
                    id,
                    request_id,
                    runtime,
                    crate::session_tools::owner_settings::go_native_pair::NativePairRuntime {
                        registry: Some(&consent_registry),
                        gate_enabled: consent_gate,
                        direct_poll: consent_direct_poll,
                        restore_generation: Some(consent_restore),
                    },
                )
                .await?
                {
                    crate::session_tools::settings_change::ConsentVerdict::Stale => {
                        crate::session_tools::settings_evidence::record_consent_rejection(
                            &mut *conn,
                            request_id,
                            "setting_changed",
                        )
                        .await?;
                    }
                    crate::session_tools::settings_change::ConsentVerdict::TargetBlocked => {
                        crate::session_tools::settings_evidence::record_consent_rejection(
                            &mut *conn,
                            request_id,
                            "target_blocked",
                        )
                        .await?;
                    }
                    crate::session_tools::settings_change::ConsentVerdict::GoPermissionRevoked => {
                        crate::session_tools::settings_evidence::record_consent_rejection(
                            &mut *conn,
                            request_id,
                            "go_permission_revoked",
                        )
                        .await?;
                    }
                    crate::session_tools::settings_change::ConsentVerdict::Expired => {
                        return Err(ApiError::new(ErrorCode::RequestNotOpen).with_details(
                            super::error::ErrorDetails {
                                current_state: Some(RequestState::Open.as_str().into()),
                                reason: Some("expired".into()),
                                ..Default::default()
                            },
                        ));
                    }
                    crate::session_tools::settings_change::ConsentVerdict::Allow => {}
                }
            }
            let outcome = requests::save_decision_in_tx(
                &mut *conn,
                id,
                request_id,
                row.generation,
                &decision,
                &key,
            )
            .await
            .map_err(|error| match error {
                RequestDomainError::NotFound(_) | RequestDomainError::ConversationNotFound(_) => {
                    ApiError::new(ErrorCode::NotFound)
                }
                RequestDomainError::Database(error) => error.into(),
                RequestDomainError::Serialization(_) => ApiError::new(ErrorCode::Internal),
            })?;
            let row = match outcome {
                DecisionResult::Committed { row, .. } => row,
                DecisionResult::IdempotentReplay { row } => {
                    // The request outlives the generic idempotency key's retention period.
                    let submitted = serde_json::to_value(&decision)
                        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
                    let submitted = requests::redact_decision(&row.request_payload, &submitted);
                    if row.decision_payload.as_ref() != Some(&submitted) {
                        return Err(ApiError::new(ErrorCode::IdempotencyConflict));
                    }
                    row
                }
                DecisionResult::Conflict {
                    winner_decision,
                    current_state,
                } => {
                    // У закрытой без решения карточки нет победителя: это не конфликт
                    // двух ответов и не внутренняя ошибка.
                    if winner_decision.is_null() {
                        return Err(ApiError::new(ErrorCode::RequestNotOpen).with_details(
                            super::error::ErrorDetails {
                                current_state: Some(current_state.as_str().into()),
                                ..Default::default()
                            },
                        ));
                    }
                    let winner_decision = serde_json::from_value(winner_decision)
                        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
                    return Err(ApiError::new(ErrorCode::DecisionConflict).with_details(
                        super::error::ErrorDetails {
                            winner_decision: Some(winner_decision),
                            current_state: Some(current_state.as_str().into()),
                            ..Default::default()
                        },
                    ));
                }
                DecisionResult::AlreadyClosed {
                    current_state,
                    reason,
                } => {
                    return Err(ApiError::new(ErrorCode::RequestNotOpen).with_details(
                        super::error::ErrorDetails {
                            current_state: Some(current_state.as_str().into()),
                            reason: Some(reason),
                            ..Default::default()
                        },
                    ));
                }
                DecisionResult::StaleGeneration => {
                    return Err(ApiError::new(ErrorCode::RequestNotOpen).with_details(
                        super::error::ErrorDetails {
                            current_state: Some(row.state.as_str().into()),
                            reason: Some("generation_advanced".into()),
                            ..Default::default()
                        },
                    ));
                }
            };
            let view = DecisionOutcomeView {
                request_id: row.id,
                winner_decision_id: row
                    .winner_decision_id
                    .ok_or_else(|| ApiError::new(ErrorCode::Internal))?,
                state: "decision_saved".into(),
                decision: serde_json::from_value(
                    row.decision_payload
                        .ok_or_else(|| ApiError::new(ErrorCode::Internal))?,
                )
                .map_err(|_| ApiError::new(ErrorCode::Internal))?,
            };
            let response =
                serde_json::to_value(&view).map_err(|_| ApiError::new(ErrorCode::Internal))?;
            if !idempotency::record(
                &mut *conn,
                o.owner_id,
                &key,
                operation,
                &hash,
                &response,
                Some(id),
            )
            .await?
            {
                return Err(ApiError::new(ErrorCode::IdempotencyConflict));
            }
            Ok((view, true))
        })
    })
    .await?;
    if trigger {
        s.dispatcher.trigger(id);
        // Решение об одобрении запуска ждёт в заданиях, а не в команде машине.
        crate::scheduler::notify_pool(&s.pool);
    }
    Ok(Json(view))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    pub machine_id: Uuid,
    /// `harness`, `model` и `effort` обязательны без `route` и запрещены с ним.
    pub harness: Option<String>,
    pub workdir: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Исполнителя выбирает политика маршрутизации владельца; без `resume_native_id` и
    /// `branch_from`.
    pub route: Option<RouteChoice>,
    /// Необязательный выбор именованной подписки Go для прямого или маршрутного запуска.
    pub go_intent: Option<crate::go_intent::GoIntentInput>,
    pub permission_mode: Option<String>,
    pub instruction_profile: Option<String>,
    pub title: Option<String>,
    pub color: Option<String>,
    #[serde(default)]
    pub group_ids: Vec<Uuid>,
    #[serde(default)]
    pub crunch: CrunchSetting,
    #[serde(default)]
    pub start: bool,
    /// Продолжить готовую историю Claude Code: только её идентификатор.
    pub resume_native_id: Option<String>,
    /// «Ветка отсюда»: новая сессия в новой рабочей копии с историей другой сессии.
    pub branch_from: Option<BranchFrom>,
}
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct BranchParams {
    /// Сообщение владельца, с которого начнётся ветка.
    pub at: Uuid,
    /// Пересчитать путь для этого агента; по умолчанию агент источника.
    pub harness: Option<String>,
    /// Пересчитать путь для этой модели; по умолчанию модель источника.
    pub model: Option<String>,
}
#[derive(Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListParams {
    /// Короткий курсор без списка просмотренных сессий. Повторы по id убирает клиент.
    pub compact: Option<bool>,
    /// all, pinned, archived, trashed, `group:<uuid>` или `children:<uuid>` для прямых потомков.
    pub filter: Option<String>,
    pub q: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupsBody {
    pub group_ids: Vec<Uuid>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadBody {
    #[schema(pattern = "^[0-9]+$")]
    pub seq: String,
}
#[utoipa::path(post,path="/api/v1/conversations",tag="conversations",params(("Idempotency-Key"=String,Header)),request_body=CreateBody,responses((status=201,description="Сессия создана",body=Created),(status=404,description="Нет машины или неизвестный тип задачи маршрута",body=super::error::ErrorEnvelope),(status=409,description="Машина не готова; machine_busy — сессию по маршруту не пускает страж машины",body=super::error::ErrorEnvelope),(status=422,description="Отказ каталога или no_executor_available маршрута",body=super::error::ErrorEnvelope)))]
async fn create(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<CreateBody>,
) -> Result<(StatusCode, Json<Created>), ApiError> {
    let route = b.route;
    let go_intent = b.go_intent;
    if route.is_none() && go_intent.is_some() && b.branch_from.is_some() {
        return Err(invalid_field("go_intent"));
    }
    if route.is_none() && go_intent.is_some() && !s.release.go_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    let (harness, model, effort) = match (&route, b.harness, b.model, b.effort) {
        (None, Some(harness), Some(model), Some(effort)) => (harness, model, effort),
        (Some(choice), None, None, None)
            if b.resume_native_id.is_none()
                && b.branch_from.is_none()
                && !choice.task_type.trim().is_empty()
                && !choice.task_type.contains('\0')
                && choice
                    .level
                    .as_deref()
                    .is_none_or(|level| routing::LEVELS.contains(&level)) =>
        {
            Default::default()
        }
        (Some(_), ..) => return Err(invalid_field("route")),
        (None, None, ..) => return Err(invalid_field("harness")),
        (None, _, None, _) => return Err(invalid_field("model")),
        (None, ..) => return Err(invalid_field("effort")),
    };
    // Ветка от именованного чата отклоняется раньше проверки старого входа:
    // история именованного профиля не копируется другой сессией.
    if route.is_none()
        && go_intent.is_none()
        && let Some(from) = &b.branch_from
        && crate::go_owner::is_named(&s.pool, from.conversation_id).await?
    {
        return Err(crate::branches::BranchError::NamedProfile.into());
    }
    // Явный запуск на модели с потерянным входом отказывает так же, как делегат: приложение
    // по этому коду показывает «Войти в OpenCode». Маршрут пропускает такого провайдера сам.
    if route.is_none()
        && go_intent.is_none()
        && crate::opencode_login::model_auth_required(&s.pool, b.machine_id, &harness, &model)
            .await?
    {
        return Err(ApiError::new(ErrorCode::HarnessAuthRequired));
    }
    let registry = s.registry.clone();
    let request = NewConversation {
        owner_id: o.owner_id,
        machine_id: b.machine_id,
        harness,
        workdir: b.workdir,
        model,
        effort,
        permission_mode: b.permission_mode,
        instruction_profile: b.instruction_profile,
        title: b.title,
        color: b.color,
        group_ids: b.group_ids,
        crunch: b.crunch,
        start: b.start,
        resume_native_id: b.resume_native_id,
        parent: None,
        worktree_source: None,
        branch_from: b.branch_from,
        canonical_workdir: false,
    };
    let result = match route {
        None => match go_intent {
            Some(intent) => {
                crate::go_owner::create_owner_direct(
                    &s.pool, &key, request, intent, &s.limits, c, &registry,
                )
                .await?
            }
            None => conversations::create(&s.pool, &key, request, &s.limits, c, &registry).await?,
        },
        Some(choice) => {
            let settings = RouteSettings {
                enabled: s.routing_enabled,
                go_execution: s.release.go_execution(),
                stale: s.routing_stale,
                guards: s.guards.clone(),
            };
            conversations::create_routed(
                &s.pool, &key, request, choice, go_intent, settings, &s.limits, c, &registry,
            )
            .await?
        }
    };
    Ok((StatusCode::CREATED, Json(result)))
}
#[utoipa::path(get,path="/api/v1/conversations/{id}/branch",tag="conversations",params(("id"=Uuid,Path),BranchParams),
    responses(
        (status=200,description="Что получит ветка с этого сообщения",body=BranchPreview),
        (status=404,description="Нет сессии или сообщения в ней",body=super::error::ErrorEnvelope),
        (status=409,description="branch_side_chat, branch_not_owner_input, branch_input_not_delivered, branch_input_rewound",body=super::error::ErrorEnvelope)
    ))]
async fn branch_preview(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<BranchParams>,
) -> Result<Json<BranchPreview>, ApiError> {
    let machine: Option<Uuid> =
        sqlx::query_scalar("select machine_id from conversations where id=$1 and owner_id=$2")
            .bind(id)
            .bind(o.owner_id)
            .fetch_optional(&s.pool)
            .await?;
    let capabilities = machine.map(|machine| s.registry.capabilities(machine));
    let result = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            Ok::<_, ApiError>(
                branches::preview(
                    &mut *conn,
                    o.owner_id,
                    id,
                    p.at,
                    p.harness.as_deref(),
                    p.model.as_deref(),
                    &capabilities.unwrap_or_default(),
                )
                .await?,
            )
        })
    })
    .await;
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct RewindParams {
    /// Сообщение владельца, на котором нажали «Откатить сюда».
    pub at: Uuid,
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/rewind",tag="conversations",params(("id"=Uuid,Path),RewindParams),
    responses(
        (status=200,description="Что даст откат на этом сообщении; почему нельзя — в unavailable_reason",body=RewindPreview),
        (status=404,description="Нет сессии или сообщения в ней",body=super::error::ErrorEnvelope)
    ))]
async fn rewind_preview(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiQuery(p): ApiQuery<RewindParams>,
) -> Result<Json<RewindPreview>, ApiError> {
    let result = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            Ok::<_, ApiError>(rewinds::preview(&mut *conn, o.owner_id, id, p.at).await?)
        })
    })
    .await;
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/rewinds",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=CreateRewind,
    responses(
        (status=201,description="Разговор откатан; повтор с тем же ключом отдаёт тот же откат",body=RewindDetail),
        (status=404,description="Нет сессии или сообщения в ней",body=super::error::ErrorEnvelope),
        (status=409,description="side_chat, not_owner_input, not_delivered, input_rewound, steer_into_foreign_turn, turn_running, queue_not_empty, unconfirmed_delivery, compaction_open, command_in_flight, rewind_unresolved, secret_request_open, background_work, not_startable, rewind_stale",body=super::error::ErrorEnvelope)
    ))]
async fn rewind_create(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(body): ApiJson<CreateRewind>,
) -> Result<(StatusCode, Json<RewindDetail>), ApiError> {
    require_instructions_capability(&s, o.owner_id, id).await?;
    let result = rewinds::create(&s.pool, o.owner_id, id, &key, body, c)
        .await
        .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok((StatusCode::CREATED, Json(result)))
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/rewinds/{rewind_id}",tag="conversations",params(("id"=Uuid,Path),("rewind_id"=Uuid,Path)),
    responses(
        (status=200,description="Откат с историей, которую получает агент, и текстом для поля ввода",body=RewindDetail),
        (status=404,description="Нет сессии или отката в ней",body=super::error::ErrorEnvelope)
    ))]
async fn rewind_detail(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, rewind_id)): ApiPath<(Uuid, Uuid)>,
) -> Result<Json<RewindDetail>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    let result = rewinds::detail(&mut conn, o.owner_id, id, rewind_id)
        .await
        .map_err(ApiError::from);
    drop(conn);
    Ok(Json(deleted_or(&s, o.owner_id, id, result).await?))
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/rewinds/{rewind_id}/undo",tag="conversations",params(("id"=Uuid,Path),("rewind_id"=Uuid,Path),("Idempotency-Key"=String,Header)),
    responses(
        (status=200,description="Откат отменён; повтор тоже 200",body=RewindDetail),
        (status=404,description="Нет сессии или отката в ней",body=super::error::ErrorEnvelope),
        (status=409,description="rewind_dispatched",body=super::error::ErrorEnvelope)
    ))]
async fn rewind_undo(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, rewind_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<RewindDetail>, ApiError> {
    let result = rewinds::undo(&s.pool, o.owner_id, id, rewind_id, &key, c)
        .await
        .map_err(ApiError::from);
    let result = deleted_or(&s, o.owner_id, id, result).await?;
    s.dispatcher.trigger(id);
    Ok(Json(result))
}

#[utoipa::path(get,path="/api/v1/conversations",tag="conversations",params(ListParams),responses((status=200,description="Список сессий",body=ListPage)))]
async fn list(
    State(s): State<AppState>,
    o: Owner,
    ApiQuery(p): ApiQuery<ListParams>,
) -> Result<Json<ListPage>, ApiError> {
    let filter = match p.filter.as_deref().unwrap_or("all") {
        "all" => ListFilter::All,
        "pinned" => ListFilter::Pinned,
        "archived" => ListFilter::Archived,
        "trashed" => ListFilter::Trashed,
        other => {
            let invalid = || ApiError::new(ErrorCode::InvalidRequest);
            let (kind, id) = other.split_once(':').ok_or_else(invalid)?;
            let id = id.parse().map_err(|_| invalid())?;
            match kind {
                "group" => ListFilter::Group(id),
                "children" => ListFilter::Children(id),
                _ => return Err(invalid()),
            }
        }
    };
    let cursor = p
        .cursor
        .as_deref()
        .map(|v| ListCursor::decode(v).ok_or_else(|| ApiError::new(ErrorCode::InvalidRequest)))
        .transpose()?;
    let result = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            if let ListFilter::Group(id) = filter {
                let owned: bool = sqlx::query_scalar(
                    "select exists(select 1 from conversation_groups where owner_id=$1 and id=$2)",
                )
                .bind(o.owner_id)
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
                if !owned {
                    return Err(ApiError::new(ErrorCode::NotFound));
                }
            }
            conversations::list_page(
                &mut *conn,
                &ListQuery {
                    owner_id: o.owner_id,
                    filter,
                    q: p.q,
                    cursor,
                    limit: p.limit.unwrap_or(50),
                },
                p.compact.unwrap_or(false),
            )
            .await
            .map_err(query_error)
        })
    })
    .await?;
    Ok(Json(result))
}
pub(super) fn query_error(e: sqlx::Error) -> ApiError {
    if matches!(e, sqlx::Error::InvalidArgument(_)) {
        ApiError::new(ErrorCode::InvalidRequest)
    } else {
        e.into()
    }
}
#[utoipa::path(get,path="/api/v1/conversations/{id}",tag="conversations",params(("id"=Uuid,Path)),responses((status=200,description="Сессия",body=ConversationDetail)))]
async fn get(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<ConversationDetail>, ApiError> {
    let d = crate::db::in_tx(&s.pool, move |conn| {
        Box::pin(async move {
            sqlx::query("set transaction isolation level repeatable read read only")
                .execute(&mut *conn)
                .await?;
            conversations::detail(&mut *conn, o.owner_id, id)
                .await?
                .ok_or_else(|| ApiError::new(ErrorCode::NotFound))
        })
    })
    .await;
    let mut d = deleted_or(&s, o.owner_id, id, d).await?;
    if !s.registry.is_reconciled(d.attributes.machine.id) {
        d.holds.push(crate::model::HoldView::MachineNotReconciled);
    }
    if !s
        .registry
        .has_capability(d.attributes.machine.id, "pilot_v1")
        && !d
            .holds
            .iter()
            .any(|h| matches!(h, crate::model::HoldView::CapabilityMissing { .. }))
    {
        let mut conn = s.pool.acquire().await?;
        let input = conversations::capability_hold_input(&mut conn, id).await?;
        if let Some(input_id) = input {
            d.holds
                .push(crate::model::HoldView::CapabilityMissing { input_id });
            if let Some(reasons) = d.queue.hold_reasons.as_array_mut() {
                reasons
                    .push(serde_json::json!({"reason":"capability_missing","input_id":input_id}));
            }
        }
    }
    Ok(Json(d))
}
#[utoipa::path(patch,path="/api/v1/conversations/{id}",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=Attributes,responses((status=200,description="Атрибуты изменены",body=ConversationDetail)))]
async fn update(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<Attributes>,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        conversations::update_attributes(&s.pool, o.owner_id, id, &key, b, c).await?,
    ))
}
#[utoipa::path(
    delete, path="/api/v1/conversations/{id}", tag="conversations",
    params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),
    responses(
        (status=204,description="Сессия удалена; повтор с тем же ключом даёт тот же ответ"),
        (status=404,description="not_found или conversation_deleted",body=super::error::ErrorEnvelope),
        (status=409,description="conversation_live: исполнение не остановлено; worktree_not_removed: рабочая копия ещё на машине",body=super::error::ErrorEnvelope)
    )
)]
async fn remove(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    crate::deletion::trash(&s.pool, o.owner_id, id, &key, c).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[utoipa::path(
    post, path="/api/v1/conversations/{id}/side", tag="conversations",
    params(("id"=Uuid,Path)),
    responses(
        (status=201,description="Боковой чат создан",body=crate::side::SideView),
        (status=200,description="Боковой чат уже есть",body=crate::side::SideView),
        (status=409,description="unsupported_harness, capability_missing, side_of_side, side_not_started, side_parent_busy",body=super::error::ErrorEnvelope)
    )
)]
async fn create_side(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    Correlation(c): Correlation,
) -> Result<(StatusCode, Json<crate::side::SideView>), ApiError> {
    let view = crate::side::create(&s.pool, o.owner_id, id, c, &s.registry).await?;
    let status = if view.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(view)))
}

#[utoipa::path(
    delete, path="/api/v1/conversations/{id}/side", tag="conversations",
    params(("id"=Uuid,Path)),
    responses(
        (status=204,description="Боковой чат остановлен и удалён; повтор безвреден"),
        (status=404,description="not_found",body=super::error::ErrorEnvelope)
    )
)]
async fn remove_side(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    crate::side::remove(&s.pool, o.owner_id, id, c).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// «Завершить» на карточке рутины: карточка уходит из ленты у всех клиентов
/// (`routine_report_dismissed`). Повтор безвреден и второго события не даёт; текст отчёта
/// остаётся в истории запусков расписания.
#[utoipa::path(
    post, path="/api/v1/conversations/{id}/routine-reports/{report_id}/dismiss", tag="conversations",
    params(("id"=Uuid,Path),("report_id"=Uuid,Path)),
    responses(
        (status=204,description="Карточка закрыта; повтор безвреден"),
        (status=404,description="not_found: нет такого разговора или карточки",body=super::error::ErrorEnvelope)
    )
)]
async fn dismiss_routine_report(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, report_id)): ApiPath<(Uuid, Uuid)>,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    crate::routines::dismiss(&s.pool, o.owner_id, id, report_id, c)
        .await
        .map_err(|error| match error {
            crate::routines::DismissError::NotFound => ApiError::new(ErrorCode::NotFound),
            crate::routines::DismissError::Db(error) => error.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/restore",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Сессия возвращена из корзины",body=ConversationDetail),(status=404,description="not_found или conversation_deleted",body=super::error::ErrorEnvelope)))]
async fn restore(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        crate::deletion::restore(&s.pool, o.owner_id, id, &key, c).await?,
    ))
}
#[utoipa::path(delete,path="/api/v1/conversations/{id}/trash",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=204,description="Сессия удалена окончательно"),(status=404,description="not_found или conversation_deleted",body=super::error::ErrorEnvelope),(status=409,description="invalid_state: сессия не в корзине",body=super::error::ErrorEnvelope)))]
async fn purge_trash(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    crate::deletion::purge(
        &s.pool,
        &*s.blobs,
        o.owner_id,
        id,
        chrono::DateTime::<chrono::Utc>::MAX_UTC,
        &key,
        c,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
#[utoipa::path(put,path="/api/v1/conversations/{id}/groups",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=GroupsBody,responses((status=200,description="Группы изменены",body=ConversationDetail)))]
async fn set_groups(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<GroupsBody>,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        conversations::set_groups(&s.pool, o.owner_id, id, &key, b.group_ids, c).await?,
    ))
}
#[utoipa::path(put,path="/api/v1/conversations/{id}/groups/{group_id}/pin",tag="conversations",params(("id"=Uuid,Path),("group_id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=200,description="Сессия закреплена в группе",body=ConversationDetail),(status=404,description="not_found или group_not_found",body=super::error::ErrorEnvelope)))]
async fn pin_in_group(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, group_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        conversations::set_group_pin(&s.pool, o.owner_id, id, group_id, true, &key, c).await?,
    ))
}
#[utoipa::path(delete,path="/api/v1/conversations/{id}/groups/{group_id}/pin",tag="conversations",params(("id"=Uuid,Path),("group_id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=204,description="Сессия откреплена в группе"),(status=404,description="not_found или group_not_found",body=super::error::ErrorEnvelope)))]
async fn unpin_in_group(
    State(s): State<AppState>,
    o: Owner,
    ApiPath((id, group_id)): ApiPath<(Uuid, Uuid)>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    conversations::set_group_pin(&s.pool, o.owner_id, id, group_id, false, &key, c).await?;
    Ok(StatusCode::NO_CONTENT)
}
#[utoipa::path(put,path="/api/v1/conversations/{id}/crunch",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=CrunchSetting,responses((status=200,description="Кранч изменён",body=ConversationDetail)))]
async fn set_crunch(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<CrunchSetting>,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        conversations::set_crunch(&s.pool, o.owner_id, id, &key, b, &s.limits, c).await?,
    ))
}
/// Отложить сессию до абсолютного времени: не дальше тридцати дней вперёд.
#[utoipa::path(put,path="/api/v1/conversations/{id}/snooze",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=SnoozeBody,responses((status=200,description="Сессия отложена",body=ConversationDetail),(status=400,description="Срок вне допустимого диапазона",body=super::error::ErrorEnvelope)))]
async fn set_snooze(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<SnoozeBody>,
) -> Result<Json<ConversationDetail>, ApiError> {
    let now = chrono::Utc::now();
    let result = conversations::set_snooze(&s.pool, o.owner_id, id, &key, b.until, now, c).await?;
    refresh_derived(&s, id, c).await?;
    Ok(Json(result))
}

/// Вернуть отложенную сессию сразу.
#[utoipa::path(delete,path="/api/v1/conversations/{id}/snooze",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),responses((status=204,description="Сессия возвращена"),(status=404,description="not_found",body=super::error::ErrorEnvelope)))]
async fn clear_snooze(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
) -> Result<StatusCode, ApiError> {
    conversations::clear_snooze(&s.pool, o.owner_id, id, &key, c).await?;
    refresh_derived(&s, id, c).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// «Без уведомлений»: все пуши сессии и её делегатов выключаются или включаются.
#[utoipa::path(put,path="/api/v1/conversations/{id}/notifications",tag="conversations",params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)),request_body=NotificationsMuteBody,responses((status=200,description="Режим уведомлений изменён",body=ConversationDetail),(status=404,description="not_found",body=super::error::ErrorEnvelope)))]
async fn set_notifications_muted(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(c): Correlation,
    ApiJson(b): ApiJson<NotificationsMuteBody>,
) -> Result<Json<ConversationDetail>, ApiError> {
    Ok(Json(
        conversations::set_notifications_muted(&s.pool, o.owner_id, id, &key, b.muted, c).await?,
    ))
}

/// Срок «Отложить» живёт в производной строке и её событии: пересчёт делает его
/// видимым списку и шапке чата без перечитывания снимка.
async fn refresh_derived(s: &AppState, id: Uuid, correlation: Uuid) -> Result<(), ApiError> {
    crate::activity::refresh_live(
        &s.pool,
        id,
        &crate::activity::Thresholds::from(&*s.activity),
        s.machines.metrics_stale_after,
        s.nudge_enabled,
        correlation,
    )
    .await?;
    Ok(())
}

#[utoipa::path(post,path="/api/v1/conversations/{id}/read",tag="conversations",params(("id"=Uuid,Path)),request_body=ReadBody,responses((status=204,description="Прочитанность сохранена")))]
async fn read(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(b): ApiJson<ReadBody>,
) -> Result<StatusCode, ApiError> {
    if b.seq.is_empty() || !b.seq.bytes().all(|c| c.is_ascii_digit()) {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let seq = b
        .seq
        .parse()
        .map_err(|_| ApiError::new(ErrorCode::InvalidRequest))?;
    conversations::mark_read(
        &s.pool,
        o.owner_id,
        id,
        seq,
        &crate::activity::Thresholds::from(&*s.activity),
        s.machines.metrics_stale_after,
        s.nudge_enabled,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
