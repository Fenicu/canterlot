//! Владельческий чат именованных профилей OpenCode Go: создание без
//! выдуманного сообщения, отправка ввода, смена модели/усилия, перезапуск и
//! ввод в идущий ход. Всё отбирается по закреплённой паре и точному
//! объявлению профиля, а не по общему каталогу или обычному входу OpenCode.

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    conversations::{
        self, CreateError, Created, NewConversation, SettingsError, SettingsPatch, SettingsView,
        SubmitMessage,
    },
    delivery::{
        LockedQueue, SubmitError, SubmitInput, SubmittedInput,
        control::{ControlError, SendNowOutcome},
    },
    events::Scope,
    executions::{self, ExecutionError, StartedExecution},
    go_accounts::{
        self, GoAccountError, GoDirectQuery, OwnerGoSelection, PlaceOwnerGoChatRequest,
        PlacedOwnerGoChat, SubmitGoInputRequest,
    },
    go_declarations,
    go_intent::GoIntentInput,
    go_named::{self, AuthorizedGoChoice, NamedChatBinding, NamedError, NamedValidationContext},
    go_policy::{GoPolicyError, NamedPolicyOrigin, NamedTurnContext},
    idempotency::{self, IdempotencyConflict},
    model::{ExecutionState, InputState, PauseReason, RunSlot},
    session::{CAPABILITY_GO_EXECUTION_V1, CAPABILITY_SEND_NOW_V1, Registry},
    session_tools::{go_selection::Actor, routing::RouteRequest},
};

/// Ошибка владельческой операции именованного чата: сохраняет доменные
/// причины, чтобы HTTP-слой отдавал честный код и причину отказа.
#[derive(Debug, thiserror::Error)]
pub enum OwnerChatError {
    #[error(transparent)]
    Create(Box<CreateError>),
    #[error(transparent)]
    Settings(SettingsError),
    #[error(transparent)]
    Submit(SubmitError),
    #[error(transparent)]
    Control(ControlError),
    #[error(transparent)]
    GoAccount(GoAccountError),
    #[error(transparent)]
    Named(NamedError),
    #[error(transparent)]
    Policy(GoPolicyError),
    #[error("invalid field: {0}")]
    InvalidField(&'static str),
    #[error("invalid state: {0}")]
    InvalidState(&'static str),
    #[error("attachment unsupported")]
    AttachmentUnsupported,
    #[error("machine unavailable")]
    MachineUnavailable,
    #[error("capability missing")]
    CapabilityMissing,
    #[error("not found")]
    NotFound,
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl crate::db::TransientError for OwnerChatError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Create(error) => crate::db::TransientError::is_transient(error.as_ref()),
            Self::Settings(error) => crate::db::TransientError::is_transient(error),
            Self::Policy(error) => {
                matches!(error, GoPolicyError::Db(error) if crate::db::is_transient(error))
            }
            Self::Db(error) => crate::db::is_transient(error),
            Self::Named(NamedError::Db(error)) | Self::GoAccount(GoAccountError::Db(error)) => {
                crate::db::is_transient(error)
            }
            Self::GoAccount(GoAccountError::Named(NamedError::Db(error))) => {
                crate::db::is_transient(error)
            }
            Self::Submit(SubmitError::Db(error)) => crate::db::is_transient(error),
            Self::Control(ControlError::Db(error)) => crate::db::is_transient(error),
            _ => false,
        }
    }
}

impl From<CreateError> for OwnerChatError {
    fn from(error: CreateError) -> Self {
        match error {
            CreateError::Db(error) => Self::Db(error),
            other => Self::Create(Box::new(other)),
        }
    }
}

impl From<SettingsError> for OwnerChatError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Db(error) => Self::Db(error),
            other => Self::Settings(other),
        }
    }
}

impl From<SubmitError> for OwnerChatError {
    fn from(error: SubmitError) -> Self {
        match error {
            SubmitError::Db(error) => Self::Db(error),
            other => Self::Submit(other),
        }
    }
}

impl From<ControlError> for OwnerChatError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Db(error) => Self::Db(error),
            other => Self::Control(other),
        }
    }
}

impl From<GoAccountError> for OwnerChatError {
    fn from(error: GoAccountError) -> Self {
        match error {
            GoAccountError::Db(error) => Self::Db(error),
            other => Self::GoAccount(other),
        }
    }
}

impl From<NamedError> for OwnerChatError {
    fn from(error: NamedError) -> Self {
        match error {
            NamedError::Db(error) => Self::Db(error),
            other => Self::Named(other),
        }
    }
}

impl From<GoPolicyError> for OwnerChatError {
    fn from(error: GoPolicyError) -> Self {
        match error {
            GoPolicyError::Db(error) => Self::Db(error),
            other => Self::Policy(other),
        }
    }
}

impl From<IdempotencyConflict> for OwnerChatError {
    fn from(_: IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

impl From<ExecutionError> for OwnerChatError {
    fn from(error: ExecutionError) -> Self {
        match error {
            ExecutionError::Db(error) => Self::Db(error),
            ExecutionError::IdempotencyConflict => Self::IdempotencyConflict,
            other => Self::Named(NamedError::Execution(other)),
        }
    }
}

/// Доверенный контекст профиля: соединение машины, поколение восстановления,
/// свежесть и настроенный владельцем источник прав и цен. Старый воркер без
/// именованного исполнения не допускается даже к объявленному профилю.
pub(crate) async fn named_context(
    conn: &mut PgConnection,
    registry: &Registry,
    machine: Uuid,
    stale_after: std::time::Duration,
) -> Result<NamedValidationContext, OwnerChatError> {
    if registry.session_info(machine).is_none() {
        return Err(OwnerChatError::MachineUnavailable);
    }
    if !registry.has_capability(machine, CAPABILITY_GO_EXECUTION_V1) {
        return Err(OwnerChatError::CapabilityMissing);
    }
    let connection_id = registry
        .connection_id(machine)
        .ok_or(OwnerChatError::MachineUnavailable)?;
    let restore: Option<Uuid> = sqlx::query_scalar("select restore_generation from installation")
        .fetch_optional(&mut *conn)
        .await?;
    let restore = restore.ok_or(OwnerChatError::MachineUnavailable)?;
    Ok(NamedValidationContext::with_authority(
        connection_id,
        restore,
        stale_after,
        registry.named_authority(),
    ))
}

pub async fn is_named(pool: &PgPool, conversation_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from go_chat_bindings where conversation_id=$1)")
        .bind(conversation_id)
        .fetch_one(pool)
        .await
}

/// Общий контекст владельческого запроса: корреляция, лимиты и реестр.
pub struct OwnerCallContext<'a> {
    pub correlation_id: Uuid,
    pub limits: &'a crate::config::LimitsConfig,
    pub registry: &'a Registry,
}

struct LockedOwnerChat {
    chat: NamedChatBinding,
    model: String,
    effort: String,
    pending: Value,
    queue: LockedQueue,
}

/// Взять строки в порядке хаба: владелец → машина → пара → очередь → разговор.
/// Привязка читается сначала без замка только ради имени пары; под замками она
/// перечитывается и сверяется с разговором.
async fn lock_owner_chat_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<LockedOwnerChat, OwnerChatError> {
    let preview = go_named::chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(OwnerChatError::NotFound)?;
    if preview.owner_id != owner_id {
        return Err(OwnerChatError::NotFound);
    }
    conversations::lock_owner(&mut *conn, owner_id).await?;
    let machine: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(preview.machine_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine.is_none() {
        return Err(OwnerChatError::NotFound);
    }
    crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &preview.account).await?;
    let queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(OwnerChatError::NotFound)?;
    type Row = (
        Uuid,
        Uuid,
        String,
        String,
        String,
        Value,
        Option<DateTime<Utc>>,
    );
    let row: Option<Row> = sqlx::query_as(
        "select owner_id, machine_id, harness, model, effort, pending_settings, trashed_at
           from conversations where id=$1 for no key update",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conv_owner, conv_machine, conv_harness, model, effort, pending, trashed)) = row
    else {
        return Err(OwnerChatError::NotFound);
    };
    let chat = go_named::chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(OwnerChatError::NotFound)?;
    if conv_owner != owner_id
        || trashed.is_some()
        || chat.owner_id != owner_id
        || chat.machine_id != conv_machine
        || conv_machine != preview.machine_id
        || chat.harness != conv_harness
        || conv_harness != preview.harness
        || chat.account != preview.account
        || chat.profile_id != preview.profile_id
    {
        return Err(OwnerChatError::NotFound);
    }
    Ok(LockedOwnerChat {
        chat,
        model,
        effort,
        pending,
        queue,
    })
}

fn pending_string(pending: &Value, key: &str) -> Option<String> {
    pending
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

async fn build_choice_in_tx(
    conn: &mut PgConnection,
    context: &NamedValidationContext,
    chat: &NamedChatBinding,
    target_model: &str,
    allow_new_revision: bool,
) -> Result<(AuthorizedGoChoice, go_declarations::GoLaunchModel), OwnerChatError> {
    if !chat.harness.eq("pi") && !chat.harness.eq("opencode") {
        return Err(OwnerChatError::Named(NamedError::Invalid("harness")));
    }
    if !valid_account(&chat.account) || target_model.is_empty() {
        return Err(OwnerChatError::Named(NamedError::Invalid("model")));
    }
    let launch = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        chat.owner_id,
        chat.machine_id,
        context.connection_id,
        context.restore_generation,
        &chat.harness,
        &chat.account,
    )
    .await?
    .ok_or(OwnerChatError::Named(NamedError::DeclarationMissing))?;
    if launch.machine_id != chat.machine_id
        || launch.harness != chat.harness
        || launch.account != chat.account
        || launch.profile_id != chat.profile_id
        || (!allow_new_revision && launch.binding_revision != chat.current_binding_revision)
    {
        return Err(OwnerChatError::Named(NamedError::DeclarationChanged(
            "chat_declaration",
        )));
    }
    if launch.account_revision < chat.last_account_revision {
        return Err(OwnerChatError::Named(NamedError::DeclarationChanged(
            "account_revision",
        )));
    }
    if launch.catalog_generation < chat.last_catalog_generation {
        return Err(OwnerChatError::Named(NamedError::DeclarationChanged(
            "catalog_generation",
        )));
    }
    if launch.catalog_state != go_declarations::CatalogState::Ready {
        return Err(OwnerChatError::Named(NamedError::DeclarationChanged(
            "catalog_state",
        )));
    }
    let detail = launch
        .model_detail(target_model)
        .cloned()
        .ok_or(OwnerChatError::Named(NamedError::ModelNotDeclared))?;
    let pricing = context
        .authority
        .resolve_price(&mut *conn, chat.owner_id, target_model)
        .await?;
    let choice = AuthorizedGoChoice::new(
        chat.owner_id,
        chat.machine_id,
        chat.harness.clone(),
        chat.account.clone(),
        chat.profile_id,
        launch.binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        target_model,
        pricing,
    );
    Ok((choice, detail))
}

fn direct_request(req: &NewConversation) -> RouteRequest {
    RouteRequest {
        task_type: "__direct".to_owned(),
        level: None,
        parent_harness: String::new(),
        parent_mode: String::new(),
        explicit_mode: Some(
            req.permission_mode
                .clone()
                .filter(|mode| !mode.is_empty())
                .unwrap_or_else(|| conversations::DEFAULT_PERMISSION_MODE.to_owned()),
        ),
        workdir: req.workdir.clone(),
        remote: false,
    }
}

/// Создать именованный чат владельца прямым выбором разрешённой модели:
/// обычный каталог моделей и метка общего входа OpenCode не требуются.
pub async fn create_owner_direct(
    pool: &PgPool,
    key: &str,
    req: NewConversation,
    intent: GoIntentInput,
    limits: &crate::config::LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
) -> Result<Created, OwnerChatError> {
    intent
        .validate_for(&req.harness, &req.model)
        .map_err(|_| OwnerChatError::InvalidField("go_intent"))?;
    let request = json!({
        "request": &req,
        "go_intent": &intent,
    });
    let limits = limits.clone();
    let registry = registry.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        req.owner_id,
        key,
        "create_conversation",
        &request,
        None,
        move |conn| {
            let registry = registry.clone();
            let limits = limits.clone();
            let req = req.clone();
            let intent = intent.clone();
            Box::pin(async move {
                conversations::session_machine(&mut *conn, req.owner_id, req.machine_id).await?;
                let context =
                    named_context(&mut *conn, &registry, req.machine_id, limits.stale_after)
                        .await?;
                let now = Utc::now();
                let direct = GoDirectQuery {
                    owner_id: req.owner_id,
                    machine_id: req.machine_id,
                    harness: req.harness.clone(),
                    model: req.model.clone(),
                    effort: Some(req.effort.clone()),
                    intent: intent.to_intent(),
                    actor: Actor::Owner,
                    now,
                    stale: limits.stale_after,
                    request: direct_request(&req),
                };
                let placed = go_accounts::place_owner_chat_in_tx(
                    &mut *conn,
                    PlaceOwnerGoChatRequest {
                        selection: OwnerGoSelection::Direct(&direct),
                        template: req.clone(),
                        limits,
                        registry: &registry,
                        correlation_id,
                        context: &context,
                    },
                )
                .await?;
                match placed {
                    PlacedOwnerGoChat::Named { created, .. } => {
                        Ok::<Created, OwnerChatError>(created)
                    }
                    PlacedOwnerGoChat::Legacy { .. } => {
                        Err(OwnerChatError::InvalidState("go_selection_missing"))
                    }
                }
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

struct OwnerSubmitAttempt<'a> {
    req: &'a SubmitMessage,
    correlation_id: Uuid,
    device_id: Option<&'a str>,
    wire_intent: Option<GoIntentInput>,
    limits: &'a crate::config::LimitsConfig,
    registry: &'a Registry,
    owner_request_hash: &'a [u8],
}

pub async fn submit_owner_message(
    pool: &PgPool,
    req: SubmitMessage,
    correlation_id: Uuid,
    device_id: Option<String>,
    wire_intent: Option<GoIntentInput>,
    limits: &crate::config::LimitsConfig,
    registry: &Registry,
) -> Result<SubmittedInput, OwnerChatError> {
    if !req.attachment_ids.is_empty() {
        return Err(OwnerChatError::AttachmentUnsupported);
    }
    let request_identity = json!({
        "owner_named_submit": 1,
        "conversation_id": req.conversation_id,
        "content": &req.content,
        "retry_of": req.retry_of,
        "go_intent": &wire_intent,
    });
    let owner_request_hash = idempotency::request_hash("submit_input", &request_identity);
    let owner_id = req.owner_id;
    let key = req.key.clone();
    let conversation_id = req.conversation_id;
    let limits = limits.clone();
    let registry = registry.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        &key,
        "submit_input",
        &request_identity,
        Some(conversation_id),
        move |conn| {
            let req = req.clone();
            let device_id = device_id.clone();
            let wire_intent = wire_intent.clone();
            let limits = limits.clone();
            let registry = registry.clone();
            let owner_request_hash = owner_request_hash.clone();
            Box::pin(async move {
                submit_owner_message_in_tx(
                    &mut *conn,
                    &OwnerSubmitAttempt {
                        req: &req,
                        correlation_id,
                        device_id: device_id.as_deref(),
                        wire_intent,
                        limits: &limits,
                        registry: &registry,
                        owner_request_hash: &owner_request_hash,
                    },
                )
                .await
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

async fn submit_owner_message_in_tx(
    conn: &mut PgConnection,
    attempt: &OwnerSubmitAttempt<'_>,
) -> Result<SubmittedInput, OwnerChatError> {
    let req = attempt.req;
    let harness: Option<String> = sqlx::query_scalar(
        "select harness from conversations where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    match harness.as_deref() {
        None => return Err(OwnerChatError::Submit(SubmitError::ConversationNotFound)),
        Some(crate::session_tools::cloud_propose::SYSTEM_HARNESS) => {
            return Err(OwnerChatError::Submit(SubmitError::SystemConversation));
        }
        Some(_) => {}
    }
    if !is_named_in_tx(&mut *conn, req.conversation_id).await? {
        return Err(OwnerChatError::Submit(SubmitError::InvalidRequest {
            reason: "named_conversation",
        }));
    }
    if !req.attachment_ids.is_empty() {
        return Err(OwnerChatError::AttachmentUnsupported);
    }
    let locked = lock_owner_chat_in_tx(&mut *conn, req.owner_id, req.conversation_id).await?;
    crate::delivery::submit::validate_message_content(&req.content, false)?;
    idempotency::validate_key(&req.key).map_err(|reason| SubmitError::InvalidRequest { reason })?;
    if let Err(error) =
        crate::guarded_copy::refuse_if_guarded_in_tx(&mut *conn, req.conversation_id).await
    {
        return Err(match error {
            crate::guarded_copy::GuardedCopyError::Protected => {
                OwnerChatError::Submit(SubmitError::GuardedCopy)
            }
            crate::guarded_copy::GuardedCopyError::Db(error) => OwnerChatError::Db(error),
            other => OwnerChatError::Db(other.into()),
        });
    }
    // Общий ключ уже проверен в транзакции идемпотентности. Если его уборка
    // прошла по сроку, неизменяемый отпечаток и исходный ответ остаются у ввода.
    #[derive(sqlx::FromRow)]
    struct StoredOwnerInput {
        id: Uuid,
        conversation_id: Uuid,
        input_seq: i64,
        command_id: Uuid,
        submission_hash: Option<Vec<u8>>,
        owner_response: Option<Value>,
    }
    let stored: Option<StoredOwnerInput> = sqlx::query_as(
        "select id, conversation_id, input_seq, command_id, submission_hash, owner_response
           from inputs where owner_id=$1 and client_idempotency_key=$2",
    )
    .bind(req.owner_id)
    .bind(&req.key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(stored) = stored {
        if stored.conversation_id != req.conversation_id
            || stored.submission_hash.as_deref() != Some(attempt.owner_request_hash)
        {
            return Err(OwnerChatError::IdempotencyConflict);
        }
        if let Some(response) = stored.owner_response {
            return serde_json::from_value(response)
                .map_err(|error| OwnerChatError::Db(sqlx::Error::Decode(Box::new(error))));
        }
        let (go_account, go_confirmed) =
            go_named::account_confirmation_in_tx(&mut *conn, req.conversation_id).await?;
        return Ok(SubmittedInput {
            input_id: stored.id,
            input_seq: stored.input_seq,
            command_id: stored.command_id,
            state: InputState::Queued,
            go_account,
            go_confirmed,
        });
    }
    let intent = go_named::chat_intent_in_tx(&mut *conn, req.owner_id, req.conversation_id).await?;
    if let Some(wire) = &attempt.wire_intent {
        wire.validate_for(&locked.chat.harness, &locked.model)
            .map_err(|_| OwnerChatError::InvalidField("go_intent"))?;
        if wire.to_intent() != intent {
            return Err(OwnerChatError::InvalidState("go_intent_mismatch"));
        }
    }
    if locked.queue.closed {
        return Err(OwnerChatError::Submit(SubmitError::ConversationClosed));
    }
    if let Some(id) = req.retry_of {
        let state: Option<String> =
            sqlx::query_scalar("select state from inputs where id=$1 and conversation_id=$2")
                .bind(id)
                .bind(req.conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
        if state.as_deref() != Some(InputState::AcceptanceUnconfirmed.as_str()) {
            return Err(OwnerChatError::Submit(SubmitError::InvalidRequest {
                reason: "invalid_retry",
            }));
        }
    }
    let target_model =
        pending_string(&locked.pending, "model").unwrap_or_else(|| locked.model.clone());
    let target_effort = pending_string(&locked.pending, "effort");
    let context = named_context(
        &mut *conn,
        attempt.registry,
        locked.chat.machine_id,
        attempt.limits.stale_after,
    )
    .await?;
    let (choice, detail) =
        build_choice_in_tx(&mut *conn, &context, &locked.chat, &target_model, false).await?;
    let effective_effort = target_effort
        .clone()
        .unwrap_or_else(|| locked.effort.clone());
    if !detail
        .efforts
        .iter()
        .any(|known| known == &effective_effort)
    {
        return Err(OwnerChatError::Named(NamedError::Invalid(
            "effort_not_declared",
        )));
    }
    let submitted = go_accounts::submit_owner_go_input_in_tx(
        &mut *conn,
        SubmitGoInputRequest {
            input: SubmitInput {
                owner_id: req.owner_id,
                conversation_id: req.conversation_id,
                idempotency_key: req.key.clone(),
                content: req.content.clone(),
                received_at: req.received_at,
                correlation_id: attempt.correlation_id,
                origin: None,
            },
            choice: &choice,
            actor: Actor::Owner,
            origin: NamedPolicyOrigin::Continuation,
            intent: intent.clone(),
            approval: None,
            target_effort: target_effort.clone(),
            context: &context,
        },
        attempt.owner_request_hash,
    )
    .await?;
    if let Some(retry_of) = req.retry_of {
        sqlx::query("update inputs set retry_of=$2 where id=$1 and retry_of is null")
            .bind(submitted.input_id)
            .bind(retry_of)
            .execute(&mut *conn)
            .await?;
        let mut queue: LockedQueue =
            sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
                .bind(req.conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        queue.pause_reasons.0.retain(
            |reason| !matches!(reason, PauseReason::UnconfirmedDelivery { input_id } if *input_id == retry_of),
        );
        let slot = queue.slot()?;
        queue
            .save(&mut *conn, &slot, None, attempt.correlation_id)
            .await?;
        crate::inplace_jobs::wait::close_unconfirmed_in_tx(
            &mut *conn,
            req.conversation_id,
            retry_of,
            attempt.correlation_id,
        )
        .await?;
    }
    sqlx::query(
        "update conversations
            set owner_waiting_since=coalesce(owner_waiting_since,clock_timestamp()),
                snoozed_until=null,
                resume_pending=false,
                resume_intent_generation=resume_intent_generation+1
          where id=$1",
    )
    .bind(req.conversation_id)
    .execute(&mut *conn)
    .await?;
    crate::prompt_suggestions::clear_in_tx(&mut *conn, req.conversation_id, attempt.correlation_id)
        .await?;
    crate::session_tools::nudge::on_input_in_tx(&mut *conn, req.conversation_id, req.received_at)
        .await?;
    crate::session_tools::continuations::on_input_in_tx(
        &mut *conn,
        req.conversation_id,
        submitted.input_seq,
        attempt.correlation_id,
    )
    .await?;
    crate::hibernate::wake_in_tx(&mut *conn, req.conversation_id, attempt.correlation_id).await?;
    crate::drafts::clear_in_tx(
        &mut *conn,
        req.conversation_id,
        attempt.device_id,
        attempt.correlation_id,
    )
    .await?;
    if submitted.input_seq == 1
        && conversations::auto_title_in_tx(
            &mut *conn,
            req.owner_id,
            req.conversation_id,
            &req.content,
        )
        .await?
    {
        conversations::emit_attributes(
            &mut *conn,
            req.owner_id,
            req.conversation_id,
            attempt.correlation_id,
        )
        .await?;
    }
    sqlx::query(
        "update go_chat_bindings
            set last_account_revision=greatest(last_account_revision,$2),
                last_catalog_generation=greatest(last_catalog_generation,$3),
                updated_at=clock_timestamp()
          where conversation_id=$1",
    )
    .bind(req.conversation_id)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .execute(&mut *conn)
    .await?;
    let (go_account, go_confirmed) =
        go_named::account_confirmation_in_tx(&mut *conn, req.conversation_id).await?;
    let mut result = submitted;
    result.go_account = go_account;
    result.go_confirmed = go_confirmed;
    let response = serde_json::to_value(&result)
        .map_err(|error| OwnerChatError::Db(sqlx::Error::Encode(Box::new(error))))?;
    sqlx::query("update inputs set owner_response=$2 where id=$1")
        .bind(result.input_id)
        .bind(&response)
        .execute(&mut *conn)
        .await?;
    Ok(result)
}

async fn is_named_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from go_chat_bindings where conversation_id=$1)")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await
}

/// Сменить модель или усилие именованного чата в пределах того же профиля.
/// Остальные поля настроек не относятся к именованному пути и отклоняются.
pub async fn change_owner_settings(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    patch: SettingsPatch,
    call: &OwnerCallContext<'_>,
) -> Result<SettingsView, OwnerChatError> {
    let correlation_id = call.correlation_id;
    if !is_named(pool, id).await? {
        return conversations::change_settings(pool, owner_id, id, key, patch, correlation_id)
            .await
            .map_err(OwnerChatError::from);
    }
    if patch.permission_mode.is_some() || patch.instruction_profile.is_some() {
        return Err(OwnerChatError::Settings(SettingsError::NamedConversation));
    }
    let request = json!({"id": id, "settings": &patch});
    let limits = call.limits.clone();
    let registry = call.registry.clone();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "change_settings",
        &request,
        Some(id),
        move |conn| {
            let registry = registry.clone();
            let limits = limits.clone();
            let patch = patch.clone();
            Box::pin(async move {
                let locked = lock_owner_chat_in_tx(&mut *conn, owner_id, id).await?;
                let model = patch
                    .model
                    .clone()
                    .or_else(|| pending_string(&locked.pending, "model"))
                    .unwrap_or_else(|| locked.model.clone());
                if model.trim().is_empty() {
                    return Err(OwnerChatError::InvalidField("model"));
                }
                let effort = patch
                    .effort
                    .clone()
                    .or_else(|| pending_string(&locked.pending, "effort"))
                    .unwrap_or_else(|| locked.effort.clone());
                if effort.trim().is_empty() {
                    return Err(OwnerChatError::InvalidField("effort"));
                }
                let context = named_context(
                    &mut *conn,
                    &registry,
                    locked.chat.machine_id,
                    limits.stale_after,
                )
                .await?;
                let (choice, detail) =
                    build_choice_in_tx(&mut *conn, &context, &locked.chat, &model, false).await?;
                if !detail.efforts.iter().any(|known| known == &effort) {
                    return Err(OwnerChatError::Settings(SettingsError::EffortNotAllowed));
                }
                let intent = go_named::chat_intent_in_tx(&mut *conn, owner_id, id).await?;
                let turn = NamedTurnContext::placement(
                    owner_id,
                    Actor::Owner,
                    NamedPolicyOrigin::Continuation,
                    &intent,
                    None,
                )?;
                let turn_context = context.clone().with_turn(Some(turn));
                go_named::recheck_policy_in_tx(&mut *conn, id, &choice, &turn_context).await?;
                let mut pending = if locked.pending.is_object() {
                    locked.pending.clone()
                } else {
                    json!({})
                };
                if let Some(next_model) = patch.model.as_deref() {
                    if next_model == locked.model {
                        if let Some(object) = pending.as_object_mut() {
                            object.remove("model");
                        }
                    } else {
                        pending["model"] = json!(next_model);
                    }
                }
                if let Some(next_effort) = patch.effort.as_deref() {
                    if next_effort == locked.effort {
                        if let Some(object) = pending.as_object_mut() {
                            object.remove("effort");
                        }
                    } else {
                        pending["effort"] = json!(next_effort);
                    }
                }
                sqlx::query(
                    "update conversations
                        set pending_settings=$2, settings_rev=settings_rev+1
                      where id=$1",
                )
                .bind(id)
                .bind(&pending)
                .execute(&mut *conn)
                .await?;
                go_named::settle_unissued_stale_named_in_tx(&mut *conn, id, correlation_id).await?;
                let view = conversations::detail(&mut *conn, owner_id, id)
                    .await?
                    .ok_or(SettingsError::NotFound)?
                    .settings;
                conversations::append(
                    &mut *conn,
                    Scope::Conversation { id },
                    "conversation_settings_changed",
                    Some(id),
                    serde_json::to_value(&view)
                        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
                    correlation_id,
                )
                .await?;
                Ok::<SettingsView, OwnerChatError>(view)
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

/// Запуск или продолжение именованного чата: выбор строится из текущей
/// действующей модели и закреплённой пары; ожидающая смена модели остаётся
/// ждать первого ввода, а не становится новым профилем.
pub async fn start_or_resume_owner(
    pool: &PgPool,
    owner_id: Uuid,
    id: Uuid,
    key: &str,
    resume: bool,
    continue_queue: bool,
    call: &OwnerCallContext<'_>,
) -> Result<StartedExecution, OwnerChatError> {
    let correlation_id = call.correlation_id;
    let limits = call.limits.clone();
    let registry = call.registry.clone();
    let owned: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and owner_id=$2 and trashed_at is null)",
    )
    .bind(id)
    .bind(owner_id)
    .fetch_one(pool)
    .await?;
    if !owned {
        return Err(OwnerChatError::NotFound);
    }
    let operation = if resume { "resume" } else { "start_execution" };
    let request = json!({"conversation_id":id,"continue_queue":continue_queue});
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        operation,
        &request,
        Some(id),
        move |conn| {
            let registry = registry.clone();
            let limits = limits.clone();
            Box::pin(async move {
                let locked = lock_owner_chat_in_tx(&mut *conn, owner_id, id).await?;
                let context = named_context(
                    &mut *conn,
                    &registry,
                    locked.chat.machine_id,
                    limits.stale_after,
                )
                .await?;
                let (choice, _) =
                    build_choice_in_tx(&mut *conn, &context, &locked.chat, &locked.model, true)
                        .await?;
                let intent = go_named::chat_intent_in_tx(&mut *conn, owner_id, id).await?;
                let turn = NamedTurnContext::placement(
                    owner_id,
                    Actor::Owner,
                    NamedPolicyOrigin::Continuation,
                    &intent,
                    None,
                )?;
                let turn_context = context.clone().with_turn(Some(turn));
                // Проверка платного допуска видит паузу этого чата. При
                // явном продолжении снимаем её под уже взятыми замками;
                // отказ запуска откатит и снятие, и событие очереди.
                if continue_queue {
                    crate::delivery::control::continue_queue_in_tx(
                        &mut *conn,
                        owner_id,
                        id,
                        correlation_id,
                    )
                    .await?;
                }
                let now = Utc::now();
                let started = go_named::start_execution_in_tx(
                    &mut *conn,
                    owner_id,
                    id,
                    &choice,
                    correlation_id,
                    now,
                    &turn_context,
                )
                .await?;
                Ok::<StartedExecution, OwnerChatError>(StartedExecution {
                    execution_id: started.execution_id,
                    generation: started.generation,
                    command_id: started.command_id,
                })
            })
        },
    )
    .await?;
    Ok(outcome.value)
}

/// «Отправить сейчас» в именованном чате: вливание в тот же ход с точной
/// привязкой исполнителя и проверкой действующих прав. Новый ход не
/// открывается, а повтор другим ключом возвращает ту же команду.
pub async fn request_send_now_named(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    key: &str,
    machine_capabilities: &[String],
    call: &OwnerCallContext<'_>,
) -> Result<SendNowOutcome, OwnerChatError> {
    let correlation_id = call.correlation_id;
    let limits = call.limits.clone();
    let registry = call.registry.clone();
    idempotency::validate_key(key).map_err(|reason| ControlError::InvalidRequest { reason })?;
    let request = json!({"conversation_id": conversation_id, "input_id": input_id});
    let capabilities = machine_capabilities.to_vec();
    let outcome = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        "request_send_now",
        &request,
        Some(conversation_id),
        move |conn| {
            let registry = registry.clone();
            let limits = limits.clone();
            let capabilities = capabilities.clone();
            Box::pin(async move {
                let locked = lock_owner_chat_in_tx(&mut *conn, owner_id, conversation_id).await?;
                if crate::guarded_copy::is_guarded_in_tx(&mut *conn, conversation_id).await? {
                    return Err(OwnerChatError::Control(ControlError::GuardedCopy));
                }
                if locked.queue.closed {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "conversation_closed",
                    }));
                }
                let input: Option<(String, Uuid)> = sqlx::query_as(
                    "select i.state, i.command_id from inputs i
                      where i.id=$1 and i.conversation_id=$2",
                )
                .bind(input_id)
                .bind(conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
                let (state, deliver_command_id) = input.ok_or(OwnerChatError::NotFound)?;
                if state != InputState::Queued.as_str() {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "input_not_queued",
                    }));
                }
                let live = executions::live(&mut *conn, conversation_id).await?;
                let (execution_id, _generation, exec_state) =
                    live.ok_or(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "no_running_turn",
                    }))?;
                if crate::rewinds::fenced(&mut *conn, execution_id).await? {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "rewind_retiring",
                    }));
                }
                if crate::rewinds::unresolved(&mut *conn, conversation_id).await? {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "rewind_unseeded",
                    }));
                }
                if !matches!(exec_state, ExecutionState::Running) {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "no_running_turn",
                    }));
                }
                let running_input_id = match locked.queue.slot()? {
                    RunSlot::Running { input_id } => input_id,
                    _ => {
                        return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                            reason: "no_running_turn",
                        }));
                    }
                };
                let _ = running_input_id;
                if !capabilities
                    .iter()
                    .any(|capability| capability == CAPABILITY_SEND_NOW_V1)
                {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "capability_missing",
                    }));
                }
                if pending_string(&locked.pending, "model").is_some()
                    || pending_string(&locked.pending, "effort").is_some()
                {
                    return Err(OwnerChatError::InvalidState("go_binding_conflict"));
                }
                let context = named_context(
                    &mut *conn,
                    &registry,
                    locked.chat.machine_id,
                    limits.stale_after,
                )
                .await?;
                let (choice, _) =
                    build_choice_in_tx(&mut *conn, &context, &locked.chat, &locked.model, false)
                        .await?;
                let intent =
                    go_named::chat_intent_in_tx(&mut *conn, owner_id, conversation_id).await?;
                let turn = NamedTurnContext::placement(
                    owner_id,
                    Actor::Owner,
                    NamedPolicyOrigin::Continuation,
                    &intent,
                    None,
                )?;
                let turn_context = context.clone().with_turn(Some(turn));
                if locked
                    .queue
                    .hold_reasons
                    .0
                    .contains(&crate::model::HoldReason::ContextMaintenance)
                {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "compacting",
                    }));
                }
                let compacting: bool = sqlx::query_scalar(
                    "select exists(select 1 from commands where conversation_id=$1
                       and kind='compact_session' and execution_id=$2
                       and delivery_state<>'completed')",
                )
                .bind(conversation_id)
                .bind(execution_id)
                .fetch_one(&mut *conn)
                .await?;
                if compacting {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "compacting",
                    }));
                }
                let open_requests: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
                    .bind(conversation_id)
                    .fetch_one(&mut *conn)
                    .await?;
                let awaiting: bool = sqlx::query_scalar::<_, Option<bool>>(
                    "select phase in ('awaiting_permission', 'awaiting_answer')
                       from executions where id=$1",
                )
                .bind(execution_id)
                .fetch_one(&mut *conn)
                .await?
                .unwrap_or(false);
                if open_requests > 0 || awaiting {
                    return Err(OwnerChatError::Control(ControlError::InvalidRequest {
                        reason: "request_open",
                    }));
                }
                let existing: Option<Uuid> = sqlx::query_scalar(
                    "select id from commands where kind in ('steer_input','go_steer')
                       and target_command_id=$1 and delivery_state<>'completed'
                     order by created_at, id limit 1",
                )
                .bind(deliver_command_id)
                .fetch_optional(&mut *conn)
                .await?;
                let now = Utc::now();
                let steer_command_id = go_named::steer_input_in_tx(
                    &mut *conn,
                    owner_id,
                    conversation_id,
                    input_id,
                    &choice,
                    correlation_id,
                    now,
                    &turn_context,
                )
                .await?;
                if let Some(existing) = existing {
                    Ok::<SendNowOutcome, OwnerChatError>(SendNowOutcome::AlreadyRequested {
                        steer_command_id: existing,
                    })
                } else {
                    Ok(SendNowOutcome::Requested { steer_command_id })
                }
            })
        },
    )
    .await?;
    Ok(outcome.value)
}
