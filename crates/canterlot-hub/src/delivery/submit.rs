use std::fmt;

use canterlot_proto::{
    limits::{
        LimitError, MAX_INPUT_META_BYTES, MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES,
        check_deliver_input,
    },
    worker::v1::{
        AttachmentRef, Command, ContentBlock as ProtoContentBlock, DeliverInput, TextBlock,
        command, content_block,
    },
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    attachments::{self, AttachmentError},
    events::{self, NewEvent, Scope},
    idempotency::{self, Begin},
    model::{CommandKind, DeliveryState, InputState, PauseReason},
};

const OPERATION: &str = "submit_input";
pub const QUEUE_LIMIT: i64 = 100;

/// Блок содержимого ввода. Владелец присылает только `text`; блоки `attachment` хаб добавляет
/// сам после текста при привязке готовых вложений.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Attachment {
        attachment_id: Uuid,
        name: String,
        mime: String,
        size: u64,
        sha256: String,
        image: bool,
    },
}

impl ContentBlock {
    pub fn from_ref(reference: &AttachmentRef) -> Result<Self, sqlx::Error> {
        Ok(Self::Attachment {
            attachment_id: Uuid::parse_str(&reference.attachment_id)
                .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
            name: reference.name.clone(),
            mime: reference.mime.clone(),
            size: reference.size,
            sha256: reference.sha256.clone(),
            image: reference.image,
        })
    }

    pub fn to_proto(&self) -> ProtoContentBlock {
        ProtoContentBlock {
            block: Some(match self {
                Self::Text { text } => content_block::Block::Text(TextBlock { text: text.clone() }),
                Self::Attachment {
                    attachment_id,
                    name,
                    mime,
                    size,
                    sha256,
                    image,
                } => content_block::Block::Attachment(AttachmentRef {
                    attachment_id: attachment_id.to_string(),
                    name: name.clone(),
                    mime: mime.clone(),
                    size: *size,
                    sha256: sha256.clone(),
                    image: *image,
                }),
            }),
        }
    }
}

#[derive(Clone)]
pub struct SubmitInput {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub idempotency_key: String,
    pub content: Vec<ContentBlock>,
    pub received_at: DateTime<Utc>,
    pub correlation_id: Uuid,
    /// Откуда пришёл ввод другой сессии; у ввода владельца пусто.
    pub origin: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SubmittedInput {
    pub input_id: Uuid,
    pub input_seq: i64,
    pub command_id: Uuid,
    pub state: InputState,
    /// Назначенная публичная подписка Go; пусто у прежнего пути.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_account: Option<String>,
    /// Воркер уже подтвердил старт назначенной подписки.
    #[serde(default)]
    pub go_confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    InputText,
    InputMeta,
    Message,
    InstructionsText,
}

pub enum SubmitError {
    IdempotencyConflict,
    KeyRaceLost,
    InvalidRequest {
        reason: &'static str,
    },
    InvalidContent {
        reason: &'static str,
    },
    QueueFull {
        limit: i64,
    },
    ResourceLimit {
        kind: LimitKind,
        limit: usize,
        actual: usize,
    },
    ConversationNotFound,
    ConversationClosed,
    /// Вопрос поднял бы боковую копию Codex, а её песочница на машине не работает.
    CodexSandboxUnavailable,
    /// Служебный разговор облачных карточек не принимает сообщений.
    SystemConversation,
    /// Разговор — защищённая родная копия: обычный ввод запрещён.
    GuardedCopy,
    Attachment(AttachmentError),
    Db(sqlx::Error),
}

fn fmt_db_error(error: &sqlx::Error, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if let sqlx::Error::Database(error) = error {
        return match error.code() {
            Some(code) => f.write_str(&code),
            None => write!(f, "{:?}", error.kind()),
        };
    }
    f.write_str(match error {
        sqlx::Error::Configuration(_) => "Configuration",
        sqlx::Error::InvalidArgument(_) => "InvalidArgument",
        sqlx::Error::Io(_) => "Io",
        sqlx::Error::Tls(_) => "Tls",
        sqlx::Error::Protocol(_) => "Protocol",
        sqlx::Error::RowNotFound => "RowNotFound",
        sqlx::Error::TypeNotFound { .. } => "TypeNotFound",
        sqlx::Error::ColumnIndexOutOfBounds { .. } => "ColumnIndexOutOfBounds",
        sqlx::Error::ColumnNotFound(_) => "ColumnNotFound",
        sqlx::Error::ColumnDecode { .. } => "ColumnDecode",
        sqlx::Error::Encode(_) => "Encode",
        sqlx::Error::Decode(_) => "Decode",
        sqlx::Error::AnyDriverError(_) => "AnyDriverError",
        sqlx::Error::PoolTimedOut => "PoolTimedOut",
        sqlx::Error::PoolClosed => "PoolClosed",
        sqlx::Error::WorkerCrashed => "WorkerCrashed",
        sqlx::Error::Migrate(_) => "Migrate",
        sqlx::Error::InvalidSavePointStatement => "InvalidSavePointStatement",
        sqlx::Error::BeginFailed => "BeginFailed",
        sqlx::Error::ConfigFile(_) => "ConfigFile",
        _ => "Unknown",
    })
}

impl fmt::Debug for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdempotencyConflict => f.write_str("IdempotencyConflict"),
            Self::KeyRaceLost => f.write_str("KeyRaceLost"),
            Self::InvalidRequest { reason } => f
                .debug_struct("InvalidRequest")
                .field("reason", reason)
                .finish(),
            Self::InvalidContent { reason } => f
                .debug_struct("InvalidContent")
                .field("reason", reason)
                .finish(),
            Self::QueueFull { limit } => f.debug_struct("QueueFull").field("limit", limit).finish(),
            Self::ResourceLimit {
                kind,
                limit,
                actual,
            } => f
                .debug_struct("ResourceLimit")
                .field("kind", kind)
                .field("limit", limit)
                .field("actual", actual)
                .finish(),
            Self::ConversationNotFound => f.write_str("ConversationNotFound"),
            Self::ConversationClosed => f.write_str("ConversationClosed"),
            Self::GuardedCopy => f.write_str("GuardedCopy"),
            Self::CodexSandboxUnavailable => f.write_str("CodexSandboxUnavailable"),
            Self::SystemConversation => f.write_str("SystemConversation"),
            Self::Attachment(error) => f.debug_tuple("Attachment").field(error).finish(),
            Self::Db(error) => {
                f.write_str("Db(")?;
                fmt_db_error(error, f)?;
                f.write_str(")")
            }
        }
    }
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdempotencyConflict => f.write_str("idempotency conflict"),
            Self::KeyRaceLost => f.write_str("idempotency key race lost"),
            Self::InvalidRequest { reason } => write!(f, "invalid request: {reason}"),
            Self::InvalidContent { reason } => write!(f, "invalid content: {reason}"),
            Self::QueueFull { limit } => write!(f, "queue limit exceeded: {limit}"),
            Self::ResourceLimit {
                kind,
                limit,
                actual,
            } => write!(
                f,
                "resource limit exceeded: {kind:?}, limit {limit}, actual {actual}"
            ),
            Self::ConversationNotFound => f.write_str("conversation not found"),
            Self::ConversationClosed => f.write_str("conversation closed"),
            Self::GuardedCopy => f.write_str("guarded copy is protected"),
            Self::CodexSandboxUnavailable => f.write_str("codex sandbox unavailable"),
            Self::SystemConversation => f.write_str("system conversation"),
            Self::Attachment(error) => write!(f, "attachment: {error}"),
            Self::Db(error) => {
                f.write_str("database error: ")?;
                fmt_db_error(error, f)
            }
        }
    }
}

impl std::error::Error for SubmitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(error) => error.source(),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for SubmitError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl From<AttachmentError> for SubmitError {
    fn from(error: AttachmentError) -> Self {
        match error {
            AttachmentError::Db(error) => Self::Db(error),
            other => Self::Attachment(other),
        }
    }
}

/// Защищённая копия под очередью ввода: ни обычный, ни служебный ввод ей не нужен,
/// а служебная строка не должна стать приставкой родительского материала.
async fn refuse_guarded(conn: &mut PgConnection, conversation_id: Uuid) -> Result<(), SubmitError> {
    match crate::guarded_copy::refuse_if_guarded_in_tx(conn, conversation_id).await {
        Ok(()) => Ok(()),
        Err(crate::guarded_copy::GuardedCopyError::Protected) => Err(SubmitError::GuardedCopy),
        Err(crate::guarded_copy::GuardedCopyError::Db(error)) => Err(SubmitError::Db(error)),
        Err(other) => Err(SubmitError::Db(other.into())),
    }
}

fn validate_content(req: &SubmitInput, has_attachments: bool) -> Result<(), SubmitError> {
    idempotency::validate_key(&req.idempotency_key)
        .map_err(|reason| SubmitError::InvalidRequest { reason })?;
    validate_message_content(&req.content, has_attachments)
}

/// Содержимое владельца: только текст; без вложений хотя бы один непустой блок.
pub(crate) fn validate_message_content(
    content: &[ContentBlock],
    has_attachments: bool,
) -> Result<(), SubmitError> {
    let mut texts = Vec::with_capacity(content.len());
    for block in content {
        match block {
            ContentBlock::Text { text } => texts.push(text),
            ContentBlock::Attachment { .. } => {
                return Err(SubmitError::InvalidContent {
                    reason: "attachment_block",
                });
            }
        }
    }
    if !has_attachments && texts.iter().all(|text| text.is_empty()) {
        return Err(SubmitError::InvalidContent { reason: "empty" });
    }
    if texts.iter().any(|text| text.contains('\0')) {
        return Err(SubmitError::InvalidContent {
            reason: "nul_character",
        });
    }
    check_bounds(content)
}

/// Пределы вместе с `reserved` байтами текста, которые хаб добавит при выдаче (история
/// после отката).
pub(crate) fn check_bounds_reserving(
    content: &[ContentBlock],
    reserved: usize,
) -> Result<(), SubmitError> {
    if reserved == 0 {
        return check_bounds(content);
    }
    let mut content = content.to_vec();
    content.push(ContentBlock::Text {
        text: " ".repeat(reserved),
    });
    check_bounds(&content)
}

/// Резервируем заголовок будущей выдачи до привязки исполнения.
pub(crate) fn check_bounds(content: &[ContentBlock]) -> Result<(), SubmitError> {
    let command = Command {
        command_id: Uuid::nil().to_string(),
        dispatch_attempt: i32::MAX as u32,
        execution_id: Uuid::nil().to_string(),
        execution_generation: i64::MAX as u64,
        kind: Some(command::Kind::DeliverInput(DeliverInput {
            input_id: Uuid::nil().to_string(),
            conversation_id: Uuid::nil().to_string(),
            content: content.iter().map(ContentBlock::to_proto).collect(),
            ..Default::default()
        })),
    };
    check_deliver_input(&command).map_err(|error| {
        let (kind, limit, actual) = match error {
            LimitError::InputText { actual } => {
                (LimitKind::InputText, MAX_INPUT_TEXT_BYTES, actual)
            }
            LimitError::InputMeta { actual } => {
                (LimitKind::InputMeta, MAX_INPUT_META_BYTES, actual)
            }
            LimitError::InstructionsText { actual } => (
                LimitKind::InstructionsText,
                canterlot_proto::limits::MAX_PRESET_TEXT_BYTES,
                actual,
            ),
            LimitError::Message { actual } => (LimitKind::Message, MAX_MESSAGE_BYTES, actual),
            LimitError::EventBatch { .. } => {
                unreachable!("command check cannot return an event batch limit")
            }
        };
        SubmitError::ResourceLimit {
            kind,
            limit,
            actual,
        }
    })?;
    Ok(())
}

enum Attempt {
    Submitted(SubmittedInput),
    LostRace,
}

/// Кто написал ввод. Пишется при вставке и повтором того же ключа не меняется: по
/// сообщению владельца ветвят и откатывают.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Author {
    /// Сам владелец: композер (сразу или отложенно) и первое сообщение ветки.
    Owner,
    /// Расписание, уведомление хаба, другая сессия.
    Other,
}

/// Что приём ввода делает с общим черновиком композера. Служебные вводы (события,
/// сообщения других сессий, планировщик, толчки) черновик владельца не трогают.
#[derive(Clone, Copy)]
enum DraftEffect<'a> {
    Keep,
    Clear(Option<&'a str>),
}

fn request_hash(req: &SubmitInput, attachments: &[Uuid], retry_of: Option<Uuid>) -> Vec<u8> {
    if attachments.is_empty() && retry_of.is_none() {
        return idempotency::request_hash(
            OPERATION,
            &json!({"conversation_id":req.conversation_id,"content":req.content}),
        );
    }
    idempotency::request_hash(
        OPERATION,
        &json!({"conversation_id": req.conversation_id, "content": req.content, "attachment_ids": attachments, "retry_of": retry_of}),
    )
}

fn replay(response: serde_json::Value) -> Result<SubmittedInput, SubmitError> {
    serde_json::from_value(response).map_err(|error| sqlx::Error::Decode(Box::new(error)).into())
}

async fn lookup_submission(
    conn: &mut PgConnection,
    req: &SubmitInput,
    hash: &[u8],
) -> Result<Option<SubmittedInput>, SubmitError> {
    #[derive(sqlx::FromRow)]
    struct Stored {
        id: Uuid,
        conversation_id: Uuid,
        input_seq: i64,
        command_id: Uuid,
        submission_hash: Option<Vec<u8>>,
        content: sqlx::types::Json<Vec<ContentBlock>>,
        attachment_ids: sqlx::types::Json<Vec<Uuid>>,
        retry_of: Option<Uuid>,
    }
    let stored: Option<Stored> = sqlx::query_as("select i.id,i.conversation_id,i.input_seq,i.command_id,i.submission_hash,i.content,i.retry_of,coalesce(c.payload->'attachment_ids',(select jsonb_agg(attachment_id order by position) from input_attachments where input_id=i.id),'[]'::jsonb) attachment_ids from inputs i join commands c on c.id=i.command_id where i.owner_id=$1 and i.client_idempotency_key=$2")
        .bind(req.owner_id).bind(&req.idempotency_key).fetch_optional(conn).await?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let stored_hash = stored.submission_hash.unwrap_or_else(|| {
        // Старые ключи могли быть удалены до миграции; исходный запрос восстанавливается из ввода.
        let original = SubmitInput {
            conversation_id: stored.conversation_id,
            content: stored
                .content
                .0
                .into_iter()
                .filter(|b| matches!(b, ContentBlock::Text { .. }))
                .collect(),
            ..req.clone()
        };
        request_hash(&original, &stored.attachment_ids, stored.retry_of)
    });
    if stored.conversation_id != req.conversation_id || stored_hash != hash {
        return Err(SubmitError::IdempotencyConflict);
    }
    Ok(Some(SubmittedInput {
        input_id: stored.id,
        input_seq: stored.input_seq,
        command_id: stored.command_id,
        state: InputState::Queued,
        go_account: None,
        go_confirmed: false,
    }))
}

async fn resolve_race(
    conn: &mut PgConnection,
    req: &SubmitInput,
    hash: &[u8],
) -> Result<SubmittedInput, SubmitError> {
    match idempotency::lookup(conn, req.owner_id, &req.idempotency_key, OPERATION, hash).await? {
        Begin::Replay(response) => replay(response),
        Begin::New | Begin::Conflict => Err(SubmitError::IdempotencyConflict),
    }
}

pub async fn submit_input(pool: &PgPool, req: SubmitInput) -> Result<SubmittedInput, SubmitError> {
    validate_content(&req, false)?;
    let hash = request_hash(&req, &[], None);
    let mut tx = crate::db::begin(pool).await?;
    match submit_attempt(
        &mut tx,
        &req,
        &hash,
        None,
        &[],
        None,
        false,
        DraftEffect::Keep,
        Author::Other,
        false,
    )
    .await
    {
        Ok(Attempt::Submitted(submitted)) => {
            tx.commit().await?;
            Ok(submitted)
        }
        Ok(Attempt::LostRace) => {
            tx.rollback().await?;
            let mut conn = pool.acquire().await?;
            resolve_race(&mut conn, &req, &hash).await
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

/// Вызывать внутри транзакции; при KeyRaceLost вызывающий обязан откатить всю транзакцию.
pub async fn submit_input_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
) -> Result<SubmittedInput, SubmitError> {
    validate_content(req, false)?;
    if !tx.is_in_transaction() {
        return Err(sqlx::Error::InvalidArgument("an outer transaction is required".into()).into());
    }
    let hash = request_hash(req, &[], None);
    match submit_attempt(
        tx,
        req,
        &hash,
        None,
        &[],
        None,
        false,
        DraftEffect::Keep,
        Author::Other,
        false,
    )
    .await?
    {
        Attempt::Submitted(submitted) => Ok(submitted),
        Attempt::LostRace => Err(SubmitError::KeyRaceLost),
    }
}

/// Служебная строка, которая не начинает ход: терминальный ввод сразу попадает в ленту,
/// а к агенту уходит приставкой к следующему выданному вводу. Очередь её не видит.
pub async fn submit_service_note_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
) -> Result<SubmittedInput, SubmitError> {
    validate_content(req, false)?;
    if !tx.is_in_transaction() {
        return Err(sqlx::Error::InvalidArgument("an outer transaction is required".into()).into());
    }
    let (input_seq, machine_id): (i64, Uuid) = sqlx::query_as(
        "select q.next_input_seq, c.machine_id
         from queue_state q join conversations c on c.id=q.conversation_id
         where q.conversation_id=$1 and c.owner_id=$2 and c.trashed_at is null
         for update of q",
    )
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(SubmitError::ConversationNotFound)?;
    refuse_guarded(&mut *tx, req.conversation_id).await?;
    let submitted = SubmittedInput {
        input_id: Uuid::now_v7(),
        input_seq,
        command_id: Uuid::now_v7(),
        state: InputState::Accepted,
        go_account: None,
        go_confirmed: false,
    };
    sqlx::query("update queue_state set next_input_seq=next_input_seq+1 where conversation_id=$1")
        .bind(req.conversation_id)
        .execute(&mut *tx)
        .await?;
    let content =
        serde_json::to_value(&req.content).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,kind,delivery_state,dispatch_attempt,payload)
         values($1,$2,$3,$4,'completed',0,$5)",
    )
    .bind(submitted.command_id)
    .bind(machine_id)
    .bind(req.conversation_id)
    .bind(CommandKind::DeliverInput.as_str())
    .bind(json!({"input_id": submitted.input_id, "conversation_id": req.conversation_id, "content": content}))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,
                            command_id,received_at,origin,service_note)
         values($1,$2,$3,$4,$5,$6,'accepted',$7,$8,$9,true)",
    )
    .bind(submitted.input_id)
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .bind(input_seq)
    .bind(&req.idempotency_key)
    .bind(&content)
    .bind(submitted.command_id)
    .bind(req.received_at)
    .bind(&req.origin)
    .execute(&mut *tx)
    .await?;
    let queued = events::append(
        tx,
        NewEvent {
            scope: Scope::Conversation {
                id: req.conversation_id,
            },
            kind: "input_queued",
            conversation_id: Some(req.conversation_id),
            execution_id: None,
            payload: json!({
                "input_id": submitted.input_id,
                "input_seq": input_seq,
                "idempotency_key": req.idempotency_key,
                // Схема ServerOp допускает в input_queued только «queued»; терминальное
                // состояние приходит следующим кадром input_state_changed.
                "state": "queued",
                "content": content,
                "origin": req.origin,
            }),
            correlation_id: req.correlation_id,
        },
    )
    .await?;
    // Ввод не ждёт выдачи: состояние сразу терминальное, и лента узнаёт об этом
    // тем же кадром, что у обычного принятого ввода.
    let accepted = events::append(
        tx,
        NewEvent {
            scope: Scope::Conversation {
                id: req.conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(req.conversation_id),
            execution_id: None,
            payload: json!({"input_id": submitted.input_id, "state": submitted.state}),
            correlation_id: req.correlation_id,
        },
    )
    .await?;
    sqlx::query("update inputs set created_seq=$2,created_at=$3,feed_seq=$4 where id=$1")
        .bind(submitted.input_id)
        .bind(queued.scope_seq)
        .bind(queued.committed_at)
        .bind(accepted.scope_seq)
        .execute(&mut *tx)
        .await?;
    Ok(submitted)
}

pub(crate) async fn submit_message_input_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
    attachments: &[Uuid],
    retry_of: Option<Uuid>,
    draft_device: Option<&str>,
) -> Result<SubmittedInput, SubmitError> {
    submit_message_input_scoped_in_tx(
        tx,
        req,
        attachments,
        retry_of,
        None,
        DraftEffect::Clear(draft_device),
        Author::Owner,
    )
    .await
}

/// Служебный ввод планировщика при срабатывании задания: черновик владельца не трогает.
pub(crate) async fn submit_scheduled_message_input_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
    attachments: &[Uuid],
    retry_of: Option<Uuid>,
    author: Author,
) -> Result<SubmittedInput, SubmitError> {
    submit_message_input_scoped_in_tx(
        tx,
        req,
        attachments,
        retry_of,
        None,
        DraftEffect::Keep,
        author,
    )
    .await
}

/// Первый ввод «Ветки отсюда»: слова владельца с вложениями исходной сессии.
pub(crate) async fn submit_owner_forwarded_input_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
    attachments: &[Uuid],
    source_conversation_id: Uuid,
) -> Result<SubmittedInput, SubmitError> {
    submit_message_input_scoped_in_tx(
        tx,
        req,
        attachments,
        None,
        Some(source_conversation_id),
        DraftEffect::Keep,
        Author::Owner,
    )
    .await
}

/// Вложения другого разговора вызывающего: источник проверяется вместо целевого.
pub async fn submit_forwarded_message_input_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
    attachments: &[Uuid],
    retry_of: Option<Uuid>,
    source_conversation_id: Uuid,
) -> Result<SubmittedInput, SubmitError> {
    submit_message_input_scoped_in_tx(
        tx,
        req,
        attachments,
        retry_of,
        Some(source_conversation_id),
        DraftEffect::Keep,
        Author::Other,
    )
    .await
}

async fn submit_message_input_scoped_in_tx(
    tx: &mut PgConnection,
    req: &SubmitInput,
    attachments: &[Uuid],
    retry_of: Option<Uuid>,
    source_conversation_id: Option<Uuid>,
    draft: DraftEffect<'_>,
    author: Author,
) -> Result<SubmittedInput, SubmitError> {
    if !tx.is_in_transaction() {
        return Err(sqlx::Error::InvalidArgument("an outer transaction is required".into()).into());
    }
    let hash = request_hash(req, attachments, retry_of);
    idempotency::validate_key(&req.idempotency_key)
        .map_err(|reason| SubmitError::InvalidRequest { reason })?;
    match idempotency::lookup(tx, req.owner_id, &req.idempotency_key, OPERATION, &hash).await? {
        Begin::Replay(response) => return replay(response),
        Begin::Conflict => return Err(SubmitError::IdempotencyConflict),
        Begin::New => {}
    }
    if let Some(submitted) = lookup_submission(tx, req, &hash).await? {
        return Ok(submitted);
    }
    attachments::check_ids(attachments)?;
    validate_content(req, !attachments.is_empty())?;
    // Прямой обычный ввод владельца — только интерактивная отправка из композера:
    // не отложенная, не пересланная из ветки или другой сессии и не служебная.
    let direct_owner_input = matches!(draft, DraftEffect::Clear(_))
        && source_conversation_id.is_none()
        && author == Author::Owner
        && req.origin.is_none();
    match submit_attempt(
        tx,
        req,
        &hash,
        retry_of,
        attachments,
        source_conversation_id,
        true,
        draft,
        author,
        direct_owner_input,
    )
    .await?
    {
        Attempt::Submitted(submitted) => Ok(submitted),
        Attempt::LostRace => Err(SubmitError::KeyRaceLost),
    }
}

#[allow(clippy::too_many_arguments)]
async fn submit_attempt(
    conn: &mut PgConnection,
    req: &SubmitInput,
    hash: &[u8],
    retry_of: Option<Uuid>,
    attachment_ids: &[Uuid],
    source_conversation_id: Option<Uuid>,
    auto_title: bool,
    draft: DraftEffect<'_>,
    author: Author,
    direct_owner_input: bool,
) -> Result<Attempt, SubmitError> {
    if crate::go_named::is_named_conversation_in_tx(&mut *conn, req.conversation_id).await? {
        return Err(SubmitError::InvalidRequest {
            reason: "named_conversation",
        });
    }
    match idempotency::lookup(conn, req.owner_id, &req.idempotency_key, OPERATION, hash).await? {
        Begin::Replay(response) => return replay(response).map(Attempt::Submitted),
        Begin::Conflict => return Err(SubmitError::IdempotencyConflict),
        Begin::New => {}
    }
    if let Some(submitted) = lookup_submission(conn, req, hash).await? {
        return Ok(Attempt::Submitted(submitted));
    }
    // Строку пары берём до очереди: запуск по сообщению владельца ждёт её без
    // ожидания. Делаем это для любого сообщения владельца: решение о запуске
    // принимается только под очередью, а порядок блокировок уже соблюдён.
    if author == Author::Owner && req.origin.is_none() {
        crate::executions::share_provider_in_tx(conn, req.owner_id, req.conversation_id).await?;
    }
    let (input_seq, closed, machine_id): (i64, bool, Uuid) = sqlx::query_as(
        "select q.next_input_seq, q.closed, c.machine_id from queue_state q join conversations c on c.id = q.conversation_id where q.conversation_id = $1 and c.owner_id = $2 and c.trashed_at is null for update of q")
        .bind(req.conversation_id).bind(req.owner_id).fetch_optional(&mut *conn).await?.ok_or(SubmitError::ConversationNotFound)?;
    // Join выше мог прочитать версию разговора до ожидания очереди. После её блокировки
    // отдельный запрос видит уже зафиксированный перенос в корзину.
    let trashed: Option<bool> = sqlx::query_scalar(
        "select trashed_at is not null from conversations where id=$1 and owner_id=$2",
    )
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    if trashed != Some(false) {
        return Err(SubmitError::ConversationNotFound);
    }
    // Очередь уже взята: регистрация защиты не вклинится между проверкой и вводом.
    refuse_guarded(&mut *conn, req.conversation_id).await?;
    match idempotency::lookup(conn, req.owner_id, &req.idempotency_key, OPERATION, hash).await? {
        Begin::Replay(response) => return replay(response).map(Attempt::Submitted),
        Begin::Conflict => return Err(SubmitError::IdempotencyConflict),
        Begin::New => {}
    }
    if let Some(submitted) = lookup_submission(conn, req, hash).await? {
        return Ok(Attempt::Submitted(submitted));
    }
    if closed {
        return Err(SubmitError::ConversationClosed);
    }
    let reserved = crate::rewinds::reserved_bytes(conn, req.conversation_id).await?;
    if reserved > 0 {
        check_bounds_reserving(&req.content, reserved)?;
    }
    if let Some(id) = retry_of {
        let valid: bool = sqlx::query_scalar("select exists(select 1 from inputs where id=$1 and conversation_id=$2 and state='acceptance_unconfirmed')").bind(id).bind(req.conversation_id).fetch_one(&mut *conn).await?;
        if !valid {
            return Err(SubmitError::InvalidRequest {
                reason: "invalid_retry",
            });
        }
    }
    let submitted = SubmittedInput {
        input_id: Uuid::now_v7(),
        input_seq,
        command_id: Uuid::now_v7(),
        state: InputState::Queued,
        go_account: None,
        go_confirmed: false,
    };
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id = $1
         and state in ('queued', 'dispatched', 'on_machine')",
    )
    .bind(req.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if queued >= QUEUE_LIMIT {
        return Err(SubmitError::QueueFull { limit: QUEUE_LIMIT });
    }

    // Ввод владельца сам становится продолжением после лимита.
    let resumed: Option<(bool, Option<DateTime<Utc>>)> = sqlx::query_as(
        "update conversations set resume_pending = false,
                resume_intent_generation = resume_intent_generation + 1
          where id = $1 and resume_pending
         returning crunch_enabled, reserve_override_until",
    )
    .bind(req.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    sqlx::query(
        "update queue_state set next_input_seq = next_input_seq + 1 where conversation_id = $1",
    )
    .bind(req.conversation_id)
    .execute(&mut *conn)
    .await?;
    let content =
        serde_json::to_value(&req.content).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    sqlx::query(
        "insert into commands (id, machine_id, conversation_id, kind, delivery_state, dispatch_attempt, payload)
         values ($1, $2, $3, $4, $5, 0, $6)",
    )
    .bind(submitted.command_id)
    .bind(machine_id)
    .bind(req.conversation_id)
    .bind(CommandKind::DeliverInput.as_str())
    .bind(DeliveryState::Held.as_str())
    .bind(json!({"input_id": submitted.input_id, "conversation_id": req.conversation_id, "content": content}))
    .execute(&mut *conn)
    .await?;
    let inserted = sqlx::query(
        "insert into inputs (id, conversation_id, owner_id, input_seq, idempotency_key,
                             content, state, command_id, received_at, retry_of,client_idempotency_key,submission_hash,origin,
                             owner_authored, direct_owner_input)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $5, $11, $12, $13, $14)
         on conflict (owner_id,client_idempotency_key) do nothing",
    )
    .bind(submitted.input_id)
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .bind(input_seq)
    .bind(&req.idempotency_key)
    .bind(&content)
    .bind(submitted.state.as_str())
    .bind(submitted.command_id)
    .bind(req.received_at)
    .bind(retry_of)
    .bind(hash)
    .bind(&req.origin)
    .bind(author == Author::Owner && req.origin.is_none())
    .bind(direct_owner_input)
    .execute(&mut *conn)
    .await?.rows_affected();
    if inserted == 0 {
        return Ok(Attempt::LostRace);
    }
    // Сообщение владельца — уже решение продолжить. Для отказов входа и подписки
    // оно ещё и поднимает исполнение. Решение принимается только под очередью:
    // раннее чтение могло устареть в обе стороны.
    if author == Author::Owner && req.origin.is_none() {
        let queue: super::LockedQueue =
            sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
                .bind(req.conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        let only_account_stop = queue.pause_reasons.0.iter().all(|reason| {
            matches!(
                reason,
                PauseReason::FatalError | PauseReason::RepeatedFailure
            )
        });
        // Перепроверка под очередью: и терминальное состояние, и пометку входа
        // проверяет сам запуск на этой же границе.
        let account_stop =
            crate::delivery::repeated_failure::account_stop_in_tx(conn, req.conversation_id)
                .await?;
        if account_stop && only_account_stop && !queue.journal_fatal_pause {
            sqlx::query("savepoint owner_restart")
                .execute(&mut *conn)
                .await?;
            let launched = crate::executions::start_held_in_tx(
                conn,
                req.owner_id,
                req.conversation_id,
                req.correlation_id,
            )
            .await;
            match launched {
                Ok(started) => {
                    let mut queue: super::LockedQueue = sqlx::query_as(
                        "select * from queue_state where conversation_id = $1 for update",
                    )
                    .bind(req.conversation_id)
                    .fetch_one(&mut *conn)
                    .await?;
                    queue.pause_reasons.0.retain(|reason| {
                        !matches!(
                            reason,
                            PauseReason::FatalError | PauseReason::RepeatedFailure
                        )
                    });
                    crate::delivery::repeated_failure::reset_streak_in_tx(conn, &mut queue).await?;
                    let slot = queue.slot()?;
                    queue
                        .save(conn, &slot, Some(started.execution_id), req.correlation_id)
                        .await?;
                    sqlx::query("release savepoint owner_restart")
                        .execute(&mut *conn)
                        .await?;
                }
                Err(crate::executions::ExecutionError::Db(error)) => {
                    // Ошибка базы внутри необязательного запуска: откатываем только
                    // его и отдаём ошибку наверх, не продолжая в отравленной транзакции.
                    sqlx::query("rollback to savepoint owner_restart")
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("release savepoint owner_restart")
                        .execute(&mut *conn)
                        .await?;
                    return Err(error.into());
                }
                Err(error) => {
                    // Доменный отказ (нет входа, убрана копия, занята пара): ввод
                    // остаётся в очереди, паузы и серия — как были.
                    sqlx::query("rollback to savepoint owner_restart")
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query("release savepoint owner_restart")
                        .execute(&mut *conn)
                        .await?;
                    tracing::debug!(
                        kind = "owner_input_resume_refused",
                        conversation_id = %req.conversation_id,
                        error = ?error,
                        "owner message did not start the account-stopped session"
                    );
                }
            }
        } else {
            // Запуска нет: снимаем только паузу одинаковых отказов, если она есть.
            crate::delivery::repeated_failure::clear_in_tx(
                conn,
                req.conversation_id,
                req.correlation_id,
            )
            .await?;
        }
    }
    // Ввод владельца взводит отметку «ждёт ответа»: итог придёт один раз, когда
    // сессия осядет и ни один делегат уже не работает. Служебные вводы её не трогают.
    if req.origin.is_none() {
        sqlx::query(
            "update conversations set owner_waiting_since=coalesce(owner_waiting_since,clock_timestamp())
             where id=$1",
        )
        .bind(req.conversation_id)
        .execute(&mut *conn)
        .await?;
    }
    crate::prompt_suggestions::clear_in_tx(conn, req.conversation_id, req.correlation_id).await?;
    // Ввод не от автопинка сбрасывает серию толчков и возвращает `exhausted` в наблюдение:
    // оркестратор или владелец вмешался, отсчёт начинается заново. Автоматическое
    // продолжение после ошибки API — тоже не вмешательство.
    let origin_kind = req
        .origin
        .as_ref()
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str);
    if origin_kind != Some("nudge") && origin_kind != Some("continuation") {
        crate::session_tools::nudge::on_input_in_tx(conn, req.conversation_id, req.received_at)
            .await?;
    }
    // Ожидающее продолжение после ошибки API этот ввод уже перекрыл: шапка чата узнаёт
    // сразу, а само задание при срабатывании увидит ввод в истории.
    if origin_kind != Some("continuation") {
        crate::session_tools::continuations::on_input_in_tx(
            conn,
            req.conversation_id,
            submitted.input_seq,
            req.correlation_id,
        )
        .await?;
    }
    // Ввод не от подписчика (будильник, событие о ребёнке, заметка хаба или сообщение
    // другой сессии) продолжает работу цели: подписку, закрытую её `idle`, надо открыть
    // снова, иначе родитель примет ожидающего делегата за закончившего. Ввод самого
    // подписчика сюда не попадает: `session_send` взводит подписку заново сам.
    if let Some(origin) = &req.origin {
        let from = origin
            .get("from")
            .and_then(Value::as_str)
            .and_then(|value| Uuid::parse_str(value).ok());
        crate::session_tools::subs::reopen_for_input_in_tx(conn, req.conversation_id, from).await?;
    }
    // Повтор как новое — решение владельца по неподтверждённому вводу: его
    // пауза больше не держит очередь.
    if let Some(id) = retry_of {
        let mut queue: super::LockedQueue =
            sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
                .bind(req.conversation_id)
                .fetch_one(&mut *conn)
                .await?;
        queue
            .pause_reasons
            .0
            .retain(|reason| *reason != PauseReason::UnconfirmedDelivery { input_id: id });
        let slot = queue.slot()?;
        queue
            .save(&mut *conn, &slot, None, req.correlation_id)
            .await?;
        crate::inplace_jobs::wait::close_unconfirmed_in_tx(
            conn,
            req.conversation_id,
            id,
            req.correlation_id,
        )
        .await?;
    }

    let title_changed = if auto_title && input_seq == 1 {
        crate::conversations::auto_title_in_tx(
            conn,
            req.owner_id,
            req.conversation_id,
            &req.content,
        )
        .await?
    } else if author == Author::Owner && req.origin.is_none() {
        crate::rewinds::name_after_rewind_in_tx(
            conn,
            req.owner_id,
            req.conversation_id,
            &req.content,
        )
        .await?
    } else {
        false
    };

    // Порядок блокировок: строка разговора выше, затем записи вложений `for share`.
    let content = if attachment_ids.is_empty() {
        content
    } else {
        let (catalog, machine) = attachments::gate_for(conn, req.conversation_id).await?;
        let refs = match source_conversation_id {
            Some(source) => {
                attachments::link_forwarded_in_tx(
                    conn,
                    req.owner_id,
                    source,
                    submitted.input_id,
                    attachment_ids,
                    &catalog,
                    &machine,
                )
                .await?
            }
            None => {
                attachments::link_in_tx(
                    conn,
                    req.owner_id,
                    req.conversation_id,
                    submitted.input_id,
                    attachment_ids,
                    &catalog,
                    &machine,
                )
                .await?
            }
        };
        let mut blocks = req.content.clone();
        for reference in &refs {
            blocks.push(ContentBlock::from_ref(reference)?);
        }
        check_bounds(&blocks)?;
        let content =
            serde_json::to_value(&blocks).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        sqlx::query("update commands set payload = payload || jsonb_build_object('content', $2::jsonb, 'attachment_ids', $3::jsonb) where id = $1")
            .bind(submitted.command_id)
            .bind(&content)
            .bind(json!(attachment_ids))
            .execute(&mut *conn)
            .await?;
        sqlx::query("update inputs set content = $2 where id = $1")
            .bind(submitted.input_id)
            .bind(&content)
            .execute(&mut *conn)
            .await?;
        content
    };

    let mut payload = json!({
        "input_id": submitted.input_id,
        "input_seq": input_seq,
        "idempotency_key": req.idempotency_key,
        "state": submitted.state,
        "content": content,
    });
    if let Some(origin) = &req.origin {
        payload["origin"] = origin.clone();
    }
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: req.conversation_id,
            },
            kind: "input_queued",
            conversation_id: Some(req.conversation_id),
            execution_id: None,
            payload,
            correlation_id: req.correlation_id,
        },
    )
    .await?;

    if let Some((enabled, until)) = resumed {
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: req.conversation_id,
                },
                kind: "crunch_changed",
                conversation_id: Some(req.conversation_id),
                execution_id: None,
                payload: json!({
                    "enabled": enabled,
                    "resume_pending": false,
                    "reserve_override_until": until
                        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                }),
                correlation_id: req.correlation_id,
            },
        )
        .await?;
    }

    if title_changed {
        crate::conversations::emit_attributes(
            conn,
            req.owner_id,
            req.conversation_id,
            req.correlation_id,
        )
        .await?;
    }

    sqlx::query("update inputs set created_seq=$2,created_at=$3 where id=$1")
        .bind(submitted.input_id)
        .bind(event.scope_seq)
        .bind(event.committed_at)
        .execute(&mut *conn)
        .await?;
    // Усыплённая сессия будится следующим вводом. Если остановка ещё в полёте, живое
    // исполнение не даст стартовать новое; тогда разбудит завершение остановки.
    crate::hibernate::wake_in_tx(conn, req.conversation_id, req.correlation_id).await?;
    let response =
        serde_json::to_value(&submitted).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    if idempotency::record(
        conn,
        req.owner_id,
        &req.idempotency_key,
        OPERATION,
        hash,
        &response,
        Some(req.conversation_id),
    )
    .await?
    {
        if let DraftEffect::Clear(device_id) = draft {
            crate::drafts::clear_in_tx(conn, req.conversation_id, device_id, req.correlation_id)
                .await?;
        }
        Ok(Attempt::Submitted(submitted))
    } else {
        Ok(Attempt::LostRace)
    }
}

impl fmt::Debug for ContentBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text { text } => f
                .debug_struct("Text")
                .field("text_bytes", &text.len())
                .finish(),
            Self::Attachment {
                attachment_id,
                size,
                ..
            } => f
                .debug_struct("Attachment")
                .field("attachment_id", attachment_id)
                .field("size", size)
                .finish_non_exhaustive(),
        }
    }
}

impl fmt::Debug for SubmitInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubmitInput")
            .field("owner_id", &self.owner_id)
            .field("conversation_id", &self.conversation_id)
            .field("idempotency_key_bytes", &self.idempotency_key.len())
            .field("content", &self.content)
            .field("received_at", &self.received_at)
            .field("correlation_id", &self.correlation_id)
            .field("from_session", &self.origin.is_some())
            .finish()
    }
}

#[cfg(test)]
mod direct_owner_input_tests {
    use super::*;
    use crate::testkit::{self, Seed};
    use canterlot_proto::worker::v1::BlockStarted;
    use chrono::Utc;
    use serde_json::Value;
    use sqlx::PgPool;
    use uuid::Uuid;

    async fn prepared(pool: &PgPool) -> (Seed, crate::executions::StartedExecution) {
        let seed = testkit::seed(pool).await;
        let started =
            crate::executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        // Попытку настоящего старта не повышаем: она остаётся нулём и после выдачи.
        sqlx::query(
            "update commands
                set payload = payload || jsonb_build_object('inline_suggestion_revision', 4::bigint)
              where execution_id = $1 and kind = 'start_execution'",
        )
        .bind(started.execution_id)
        .execute(pool)
        .await
        .unwrap();
        (seed, started)
    }

    async fn accepted_input(
        pool: &PgPool,
        seed: &Seed,
        execution: &crate::executions::StartedExecution,
        submitted: &SubmittedInput,
    ) {
        sqlx::query(
            "update commands set execution_id = $2, execution_generation = $3,
                    dispatch_attempt = 1
              where id = $1",
        )
        .bind(submitted.command_id)
        .bind(execution.execution_id)
        .bind(execution.generation)
        .execute(pool)
        .await
        .unwrap();
        // Выдача переводит ввод в `dispatched` до первого кадра машины.
        sqlx::query("update inputs set state = 'dispatched' where command_id = $1")
            .bind(submitted.command_id)
            .execute(pool)
            .await
            .unwrap();
        // Как на машине: сначала начало передачи, затем приём.
        crate::delivery::receipts::apply_input_receipt(
            pool,
            submitted.command_id,
            1,
            crate::delivery::receipts::InputReceipt::TransmissionStarted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        crate::delivery::receipts::apply_input_receipt(
            pool,
            submitted.command_id,
            1,
            crate::delivery::receipts::InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let _ = seed;
    }

    async fn block_revision(
        pool: &PgPool,
        seed: &Seed,
        execution: &crate::executions::StartedExecution,
        command: Uuid,
    ) -> Option<i64> {
        let block = Uuid::now_v7();
        let run = crate::blocks::ExecutionRef {
            execution_id: execution.execution_id,
            conversation_id: seed.conversation_id,
            machine_id: seed.machine_id,
        };
        let fact = BlockStarted {
            block_id: block.to_string(),
            rev: 0,
            kind: "text".into(),
            input_command_id: command.to_string(),
            agent: "main".into(),
            model: "demo".into(),
            main_assistant_text: true,
            inline_suggestion_revision: 4,
            ..Default::default()
        };
        let mut conn = pool.acquire().await.unwrap();
        crate::blocks::start_block(&mut conn, &run, &fact, Uuid::now_v7())
            .await
            .unwrap();
        sqlx::query_scalar("select inline_suggestion_revision from blocks where block_id = $1")
            .bind(block)
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    }

    fn input_request(seed: &Seed, key: &str) -> SubmitInput {
        SubmitInput {
            owner_id: seed.owner_id,
            conversation_id: seed.conversation_id,
            idempotency_key: key.to_owned(),
            content: vec![ContentBlock::Text {
                text: "hello".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        }
    }

    async fn direct_bit(pool: &PgPool, command: Uuid) -> bool {
        sqlx::query_scalar("select i.direct_owner_input from inputs i where i.command_id = $1")
            .bind(command)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Положительный путь — настоящий композер; отложенная отправка и первое сообщение
    /// ветки остаются без признака, даже когда их автор — владелец.
    #[tokio::test]
    async fn only_interactive_owner_submission_reaches_block_provenance() {
        let pool = testkit::db().await;
        let (seed, execution) = prepared(&pool).await;

        let positive = crate::conversations::submit_message(
            &pool,
            crate::conversations::SubmitMessage {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: Utc::now(),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(direct_bit(&pool, positive.command_id).await);
        accepted_input(&pool, &seed, &execution, &positive).await;
        assert_eq!(
            block_revision(&pool, &seed, &execution, positive.command_id).await,
            Some(4)
        );

        let delayed_req = input_request(&seed, "sched:delayed");
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let delayed =
            submit_scheduled_message_input_in_tx(&mut tx, &delayed_req, &[], None, Author::Owner)
                .await
                .unwrap();
        tx.commit().await.unwrap();
        assert!(!direct_bit(&pool, delayed.command_id).await);
        accepted_input(&pool, &seed, &execution, &delayed).await;
        assert_eq!(
            block_revision(&pool, &seed, &execution, delayed.command_id).await,
            None
        );

        let source = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
        let forwarded_req = input_request(&seed, "branch:first");
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let forwarded = submit_owner_forwarded_input_in_tx(&mut tx, &forwarded_req, &[], source)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert!(!direct_bit(&pool, forwarded.command_id).await);
        accepted_input(&pool, &seed, &execution, &forwarded).await;
        assert_eq!(
            block_revision(&pool, &seed, &execution, forwarded.command_id).await,
            None
        );

        // Строка вместо числа в метаданных не должна ломать приём: блок остаётся
        // без ревизии, а не падает на приведении типа.
        sqlx::query(
            "update commands
                set payload = jsonb_set(payload, '{inline_suggestion_revision}',
                                        to_jsonb('4'::text))
              where execution_id = $1 and kind = 'start_execution'",
        )
        .bind(execution.execution_id)
        .execute(&pool)
        .await
        .unwrap();
        let malformed = crate::conversations::submit_message(
            &pool,
            crate::conversations::SubmitMessage {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                key: Uuid::now_v7().to_string(),
                content: vec![ContentBlock::Text {
                    text: "hello".into(),
                }],
                attachment_ids: Vec::new(),
                retry_of: None,
                received_at: Utc::now(),
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        accepted_input(&pool, &seed, &execution, &malformed).await;
        assert_eq!(
            block_revision(&pool, &seed, &execution, malformed.command_id).await,
            None,
            "a malformed start revision degrades to literal text"
        );

        let start_payload: Value = sqlx::query_scalar(
            "select payload from commands where execution_id = $1 and kind = 'start_execution'",
        )
        .bind(execution.execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(start_payload["inline_suggestion_revision"], "4");
    }
}
