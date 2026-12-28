use axum::{Json, extract::State, http::StatusCode};
use canterlot_proto::{
    go_declarations::{valid_launch_effort, valid_launch_model},
    limits::valid_account,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use super::{
    AppState,
    auth::{IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, current_correlation, invalid_field, with_correlation},
    extract::ApiJson,
};
use crate::{
    executions::StartedExecution,
    go_native_approval::{
        ApprovalError,
        reservation::ReservationError,
        start::{self, NativeStartBody, NativeStartError, NativeStartTicket},
    },
    idempotency,
    quota_turns::TurnAssignmentError,
};

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(create_native_go))
}

#[derive(Serialize, Deserialize, ToSchema)]
struct NativeStartReceipt {
    conversation_id: Uuid,
    /// Запись создания ещё не подтверждает запуск воркером.
    started: bool,
}

#[derive(Serialize, Deserialize)]
struct CommittedStart<T> {
    receipt: T,
    // Повтор читает только квитанцию. Билет существует лишь в процессе,
    // получившем подтверждение первого commit.
    #[serde(skip)]
    ticket: Option<NativeStartTicket>,
}

#[utoipa::path(post,path="/api/v1/conversations/go-native",tag="conversations",
    params(("Idempotency-Key"=String,Header)),request_body=NativeStartBody,
    responses(
        (status=201,description="Новая пустая сессия сохранена; запуск воркером ещё не подтверждён",body=NativeStartReceipt),
        (status=400,description="Неподдерживаемые поля или неверный выбор",body=super::error::ErrorEnvelope),
        (status=401,description="Нет сеанса владельца",body=super::error::ErrorEnvelope),
        (status=403,description="Запрос не прошёл проверку CSRF",body=super::error::ErrorEnvelope),
        (status=404,description="Машина не найдена",body=super::error::ErrorEnvelope),
        (status=409,description="Запуск закрыт, выбор устарел, машина не готова или ключ занят другим запросом",body=super::error::ErrorEnvelope),
        (status=422,description="Рабочая папка или режим разрешений не разрешены",body=super::error::ErrorEnvelope),
        (status=503,description="Хаб недоступен для записи",body=super::error::ErrorEnvelope)
    ))]
async fn create_native_go(
    State(state): State<AppState>,
    owner: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiJson(body): ApiJson<NativeStartBody>,
) -> Result<(StatusCode, Json<NativeStartReceipt>), ApiError> {
    let correlation = current_correlation().unwrap_or_default();
    // Отмена HTTP не должна отбирать билет, пока PostgreSQL завершает commit.
    let receipt = tokio::spawn(with_correlation(
        correlation,
        commit_and_enqueue(state, owner.owner_id, key, body),
    ))
    .await
    .map_err(|error| sqlx::Error::Protocol(format!("native Go Start task failed: {error}")))??;
    Ok((StatusCode::CREATED, Json(receipt)))
}

async fn commit_and_enqueue(
    state: AppState,
    owner: Uuid,
    key: String,
    body: NativeStartBody,
) -> Result<NativeStartReceipt, ApiError> {
    let pool = state.pool.clone();
    let request = body.clone();
    let shutdown = state.shutdown.clone();
    let created = idempotency::run_with_transaction(
        &pool,
        owner,
        &key,
        start::CREATE_OPERATION,
        &request,
        // После удаления чата ключ всё ещё относится к исходному созданию.
        None,
        move |tx| {
            Box::pin(async move {
                if !state.release.go_native_execution() {
                    return Err(ApiError::new(ErrorCode::CapabilityMissing));
                }
                check_writable(&state)?;
                validate(&body)?;
                let ticket = start::reserve_owner_in_tx(
                    tx,
                    &state.registry,
                    owner,
                    state.installation.restore_generation,
                    &body,
                    &state.limits,
                )
                .await
                .map_err(map_error)?
                .ok_or_else(|| ApiError::new(ErrorCode::GoAccountsConflict))?;
                check_writable(&state)?;
                Ok::<_, ApiError>(CommittedStart {
                    receipt: NativeStartReceipt {
                        conversation_id: ticket.conversation(),
                        started: false,
                    },
                    ticket: Some(ticket),
                })
            })
        },
    )
    .await?
    .value;
    if !shutdown.is_cancelled()
        && let Some(ticket) = created.ticket
        && let Err(error) = ticket.enqueue()
    {
        tracing::debug!(%error, conversation_id = %created.receipt.conversation_id, "native Go Start handoff unavailable");
    }
    Ok(created.receipt)
}

pub(super) async fn resume(
    state: AppState,
    owner: Uuid,
    conversation: Uuid,
    key: String,
    continue_queue: bool,
    correlation: Uuid,
) -> Result<StartedExecution, ApiError> {
    if !state.release.go_native_execution() {
        return Err(ApiError::new(ErrorCode::CapabilityMissing));
    }
    // Потеря HTTP-ответа не прерывает единственную выдачу после commit.
    let task = async move {
        let pool = state.pool.clone();
        let shutdown = state.shutdown.clone();
        let committed = idempotency::run_with_transaction(
            &pool,
            owner,
            &key,
            "resume_go_native",
            &(conversation, continue_queue),
            Some(conversation),
            move |tx| {
                Box::pin(async move {
                    check_writable(&state)?;
                    let ticket = start::reserve_resume_in_tx(
                        tx,
                        &state.registry,
                        owner,
                        state.installation.restore_generation,
                        conversation,
                        continue_queue,
                        &state.limits,
                    )
                    .await
                    .map_err(map_error)?
                    .ok_or_else(|| ApiError::new(ErrorCode::GoAccountsConflict))?;
                    check_writable(&state)?;
                    let started = ticket.execution();
                    Ok::<_, ApiError>(CommittedStart {
                        receipt: StartedExecution {
                            execution_id: started.execution_id,
                            generation: started.generation,
                            command_id: started.command_id,
                        },
                        ticket: Some(ticket),
                    })
                })
            },
        )
        .await?
        .value;
        if !shutdown.is_cancelled()
            && let Some(ticket) = committed.ticket
            && let Err(error) = ticket.enqueue()
        {
            tracing::debug!(%error, conversation_id = %conversation, "native Go resume handoff unavailable");
        }
        Ok(committed.receipt)
    };
    tokio::spawn(with_correlation(correlation, task))
        .await
        .map_err(|error| sqlx::Error::Protocol(format!("native Go resume task failed: {error}")))?
}

fn check_writable(state: &AppState) -> Result<(), ApiError> {
    if state.shutdown.is_cancelled() {
        return Err(ApiError::new(ErrorCode::DbUnavailable));
    }
    Ok(())
}

fn validate(body: &NativeStartBody) -> Result<(), ApiError> {
    if body.machine_id.is_nil() {
        return Err(invalid_field("machine_id"));
    }
    if !valid_account(&body.label) {
        return Err(invalid_field("label"));
    }
    if body.revision.len() != 43
        || !body
            .revision
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid_field("revision"));
    }
    if !matches!(body.harness.as_str(), "opencode" | "pi") {
        return Err(invalid_field("harness"));
    }
    if !valid_launch_model(&body.model) {
        return Err(invalid_field("model"));
    }
    if !valid_launch_effort(&body.effort) {
        return Err(invalid_field("effort"));
    }
    if body.permission_mode.is_empty() || body.permission_mode.contains('\0') {
        return Err(invalid_field("permission_mode"));
    }
    Ok(())
}

fn map_error(error: NativeStartError) -> ApiError {
    use NativeStartError as E;
    match error {
        E::Db(error)
        | E::Approval(ApprovalError::Db(error))
        | E::Reserve(
            ReservationError::Db(error)
            | ReservationError::Proof(ApprovalError::Db(error))
            | ReservationError::Assignment(TurnAssignmentError::Db(error)),
        ) => error.into(),
        E::Create(error) => error.into(),
        E::Execution(error) => error.into(),
        E::Reserve(ReservationError::Assignment(_)) => ApiError::new(ErrorCode::Internal),
    }
}
