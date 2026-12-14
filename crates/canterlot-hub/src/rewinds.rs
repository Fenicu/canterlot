//! «Откатить сюда»: сессия продолжает разговор с одного из сообщений владельца так, будто
//! этого сообщения и всего после него не было.
//!
//! Откат текстовый: прежнее исполнение останавливается, новое начинает свежую родную сессию
//! CLI, а историю до точки отката хаб отдаёт ему приставкой к первому вводу, как «Ветка
//! отсюда». Файлы и коммиты не откатываются.
//!
//! Состояния строки отката: `pending` (ничего ещё не ушло, можно вернуть) → `dispatched`
//! (приставка ушла) → `seeded` (свежая сессия приняла ввод с приставкой); либо `undone`.
//!
//! Забор: исполнения с поколением не старше `fence_generation` самого нового не отменённого
//! отката знают откаченное. Им не уходит работа, их родная сессия не продолжается и не
//! форкается. Исполнение, остановку которого заказал откат или его отмена, отгорожено и
//! отметкой `executions.retired_reason`.
//!
//! Откат не берёт замков чужих разговоров. Порядок внутри своего (общий порядок хаба,
//! docs/design/README.md):
//!
//! - откат: провайдер → очередь → строка разговора → счётчик;
//! - отмена: очередь → строка отката → строка разговора → счётчик;
//! - захват отправки работы модели: очередь → строка команды;
//! - приём журнала и переход состояния отгороженного исполнения: курсор → провайдер →
//!   очередь → строка разговора → счётчики;
//! - отложенный запуск: провайдер → очередь. Под уже взятой очередью строка провайдера не
//!   ждётся.
//!
//! Боковые копии и «Ветка отсюда» читают состояние источника одним запросом без замков
//! (`executions::fork_source`, `branches::history_before`). Всё, что прочитало источник до
//! фиксации отката, считается созданным раньше него, когда бы ни записались его команды:
//! граница — момент чтения. Порядок боковых чатов и удаления записан там же («Боковые
//! копии и удаление»): откат в нём не участвует и чужих замков им не добавляет.

use std::collections::{HashMap, HashSet};

use canterlot_proto::limits::{
    LimitError, MAX_INPUT_TEXT_BYTES, MAX_MESSAGE_BYTES, check_deliver_input,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row, postgres::PgRow, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    conversations::time,
    delivery::LockedQueue,
    events::{self, NewEvent, Scope},
    executions::{self, ExecutionError},
    history::{AttachmentView, InputContentBlock},
    idempotency::{self, IdempotencyConflict},
    model::{ExecutionState, HoldReason, PauseReason, RunSlot},
};

const OPERATION: &str = "rewind_conversation";
const UNDO_OPERATION: &str = "undo_rewind";
/// Причина остановки в команде и отметка отгороженного исполнения.
const REWOUND: &str = "rewound";
const REWIND_UNDONE: &str = "rewind_undone";
/// Начало приставки: по нему агент понимает, что произошло и чего откат не делает.
const PREFACE_INTRO: &str = "Разговор откатили к одному из сообщений владельца: всё, что было \
     после него, отменено и тебе не показывается. Файлы и коммиты при этом не откатывались — \
     рабочая копия может отличаться от того, что следует из истории ниже.";
const PREFACE_OUTRO: &str = "Ниже история до точки отката, дальше — новое сообщение.";
const NO_HISTORY: &str = "_До точки отката сообщений не было._";
const TRIMMED: &str = "_Начало истории опущено._";
/// Место, которое занимает приставка без истории и фактов git, с запасом.
const PREFACE_RESERVE: usize = 1024;
/// Сколько коммитов называет приставка и сколько символов от их заголовков.
const PREFACE_COMMITS: usize = 10;
const PREFACE_SUBJECT_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RewindState {
    Pending,
    Dispatched,
    Seeded,
    Undone,
}

impl RewindState {
    fn parse(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "pending" => Ok(Self::Pending),
            "dispatched" => Ok(Self::Dispatched),
            "seeded" => Ok(Self::Seeded),
            "undone" => Ok(Self::Undone),
            _ => Err(sqlx::Error::Protocol("unknown rewind state".into())),
        }
    }
}

/// Почему откатить нельзя.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RewindRefusal {
    SideChat,
    NotOwnerInput,
    NotDelivered,
    InputRewound,
    SteerIntoForeignTurn,
    RewindUnresolved,
    TurnRunning,
    QueueNotEmpty,
    UnconfirmedDelivery,
    CompactionOpen,
    /// Команда, способная начать ход, уже могла дойти до машины.
    CommandInFlight,
    SecretRequestOpen,
    BackgroundWork,
    NotStartable,
}

impl RewindRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SideChat => "side_chat",
            Self::NotOwnerInput => "not_owner_input",
            Self::NotDelivered => "not_delivered",
            Self::InputRewound => "input_rewound",
            Self::SteerIntoForeignTurn => "steer_into_foreign_turn",
            Self::RewindUnresolved => "rewind_unresolved",
            Self::TurnRunning => "turn_running",
            Self::QueueNotEmpty => "queue_not_empty",
            Self::UnconfirmedDelivery => "unconfirmed_delivery",
            Self::CompactionOpen => "compaction_open",
            Self::CommandInFlight => "command_in_flight",
            Self::SecretRequestOpen => "secret_request_open",
            Self::BackgroundWork => "background_work",
            Self::NotStartable => "not_startable",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RewindError {
    #[error("conversation, input or rewind not found")]
    NotFound,
    #[error("rewind refused: {}", .0.as_str())]
    Refused(RewindRefusal),
    /// Лента ушла вперёд после предпросмотра.
    #[error("rewind is stale")]
    Stale,
    /// Приставка уже ушла агенту: вернуть нечего.
    #[error("rewind already dispatched")]
    Dispatched,
    #[error("idempotency conflict")]
    IdempotencyConflict,
    /// Строка пары провайдера занята под очередью: откат повторяют целиком.
    #[error("provider row is busy")]
    ProviderBusy,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

impl From<IdempotencyConflict> for RewindError {
    fn from(_: IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

impl crate::db::TransientError for RewindError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Db(error) => crate::db::is_transient(error),
            Self::ProviderBusy => true,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GitCommit {
    pub sha: String,
    pub subject: String,
}

/// Что поменялось в git за ход сообщения и позже. Откат этого не отменяет.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct GitSummary {
    pub commits: Vec<GitCommit>,
    pub files_count: i64,
    /// У какого-то хода фактов нет или они обрезаны.
    pub partial: bool,
}

/// Вложение сообщения, которое возвращается в поле ввода.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RestoreAttachment {
    pub attachment_id: Uuid,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub sha256: String,
    pub image: bool,
    /// Лежит в этой сессии: только такое можно приложить заново. Пересланное из другой
    /// сессии называется, но не прикладывается.
    pub owned: bool,
}

/// Что даст откат на этом сообщении и можно ли его сделать сейчас.
#[derive(Serialize, ToSchema)]
pub struct RewindPreview {
    /// Ввод, по которому пройдёт разрез; пуст, если само сообщение не годится.
    #[schema(required = true)]
    pub cut_input_id: Option<Uuid>,
    /// Сообщение было влито в идущий ход: разрез перенесён на ввод, открывший ход.
    pub snapped: bool,
    pub restore_text: String,
    pub restore_attachments: Vec<RestoreAttachment>,
    /// Сколько сообщений и ответов скроется.
    pub hidden_items: i64,
    pub git: GitSummary,
    pub excerpt_bytes: i64,
    pub truncated: bool,
    /// Голова ленты разговора: её и присылает создание.
    pub head_seq: String,
    pub available: bool,
    #[schema(required = true)]
    pub unavailable_reason: Option<RewindRefusal>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateRewind {
    pub input_id: Uuid,
    /// `head_seq` предпросмотра.
    pub expected_head_seq: String,
}

/// Строка ленты «Откат».
#[derive(Serialize, ToSchema)]
pub struct RewindView {
    pub id: Uuid,
    /// Сообщение, на котором нажали «Откатить сюда».
    pub input_id: Uuid,
    /// Ввод, по которому разрезано.
    pub cut_input_id: Uuid,
    /// Место разреза в ленте: скрыто всё отсюда до самой строки отката.
    pub from_seq: String,
    pub state: RewindState,
    /// Сколько сообщений и ответов скрыто: снято при создании и дальше не меняется.
    pub hidden_items: i64,
    pub excerpt_bytes: i64,
    pub truncated: bool,
    #[schema(required = true)]
    pub git_summary: Option<GitSummary>,
    pub restore_text_bytes: i64,
    pub restore_attachments: Vec<RestoreAttachment>,
    pub created_seq: String,
    pub created_at: String,
    /// Откат, скрывший эту строку отката.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewound_by: Option<Uuid>,
}

/// Незавершённый откат: история свежей сессии ещё не принята.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ActiveRewindView {
    pub id: Uuid,
    pub state: RewindState,
}

/// Откат с историей и текстом, который лента не носит.
#[derive(Serialize, ToSchema)]
pub struct RewindDetail {
    #[serde(flatten)]
    pub rewind: RewindView,
    /// История, которую получает агент.
    pub excerpt: String,
    pub restore_text: String,
}

/// Сохранённый ответ ключа идемпотентности: повтор читает тот же откат заново.
#[derive(Serialize, Deserialize)]
struct Created {
    id: Uuid,
}

/// Строка разговора в общем порядке: после очереди и раньше счётчиков событий.
pub(crate) async fn lock_row(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(conversation_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Отгорожено ли исполнение: знает откаченное или гаснет по заказу отката.
pub(crate) async fn fenced(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "select e.retired_reason is not null
                or exists(select 1 from conversation_rewinds r
                           where r.conversation_id=e.conversation_id and r.state<>'undone'
                             and r.fence_generation>=e.generation)
           from executions e where e.id=$1",
    )
    .bind(execution_id)
    .fetch_optional(conn)
    .await?
    .unwrap_or(false))
}

/// Работу модели вне обычной выдачи (цель, сжатие, решение, вливание) исполнению не дают:
/// отгороженному и свежему, пока ему не ушла история.
pub(crate) async fn model_work_blocked(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<bool, sqlx::Error> {
    Ok(fenced(conn, execution_id).await?
        || sqlx::query_scalar(
            "select exists(select 1 from executions e join conversation_rewinds r
                    on r.conversation_id=e.conversation_id and r.state='pending'
              where e.id=$1)",
        )
        .bind(execution_id)
        .fetch_one(conn)
        .await?)
}

/// Живое исполнение разговора отгорожено.
pub(crate) async fn live_fenced(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    match executions::live(&mut *conn, conversation_id).await? {
        Some((execution_id, _, _)) => fenced(conn, execution_id).await,
        None => Ok(false),
    }
}

/// Откат разговора ещё не засеян: свежая сессия не получила историю.
pub(crate) async fn unresolved(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from conversation_rewinds
          where conversation_id=$1 and state in ('pending','dispatched'))",
    )
    .bind(conversation_id)
    .fetch_one(conn)
    .await
}

/// Единственный незавершённый откат разговора для снимка. Дальнейшие переходы приходят
/// событиями `session_rewound` и `rewind_updated`.
pub(crate) async fn active(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<ActiveRewindView>, sqlx::Error> {
    sqlx::query_as::<_, (Uuid, String)>(
        "select id,state from conversation_rewinds
          where conversation_id=$1 and state in ('pending','dispatched')",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?
    .map(|(id, state)| {
        Ok(ActiveRewindView {
            id,
            state: RewindState::parse(&state)?,
        })
    })
    .transpose()
}

/// Откат, отгородивший поколение, которое записало задачи или цель.
pub(crate) async fn generation_mark(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    generation: i64,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select canterlot_rewound_generation($1,$2)")
        .bind(conversation_id)
        .bind(generation)
        .fetch_one(conn)
        .await
}

/// Место под приставку: пока откат не засеян, ввод обязан уместиться вместе с ней.
pub(crate) async fn reserved_bytes(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<usize, sqlx::Error> {
    Ok(if unresolved(conn, conversation_id).await? {
        PREFACE_RESERVE
    } else {
        0
    })
}

/// Отметка отката в событии, уже записанном этой транзакцией.
pub(crate) async fn mark_event_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    scope_seq: i64,
    rewound_by: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let Some(rewound_by) = rewound_by else {
        return Ok(());
    };
    sqlx::query(
        "update events set payload=payload||jsonb_build_object('rewound_by',$3::uuid)
          where scope=$1 and scope_seq=$2",
    )
    .bind(
        Scope::Conversation {
            id: conversation_id,
        }
        .key(),
    )
    .bind(scope_seq)
    .bind(rewound_by)
    .execute(conn)
    .await?;
    Ok(())
}

/// Откат, которому принадлежит блок. Разбор цепочки блока нужен только разговору с откатом:
/// приём журнала обычной сессии блоки ради этого не читает.
pub(crate) async fn block_mark(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    block_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let rewound: bool = sqlx::query_scalar(
        "select exists(select 1 from conversation_rewinds
          where conversation_id=$1 and state<>'undone')",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if !rewound {
        return Ok(None);
    }
    sqlx::query_scalar("select canterlot_rewound_block($1)")
        .bind(block_id)
        .fetch_one(conn)
        .await
}

/// Откат, которому принадлежит запись ленты не из вводов и блоков.
pub(crate) async fn item_mark(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    seq: i64,
    execution_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select canterlot_rewound_item($1,$2,$3)")
        .bind(conversation_id)
        .bind(seq)
        .bind(execution_id)
        .fetch_one(conn)
        .await
}

/// Разрез по выбранному сообщению и то, что вернуть в поле ввода.
struct Cut {
    cut_input_id: Uuid,
    from_seq: i64,
    snapped: bool,
    restore_text: String,
    restore_attachments: Vec<RestoreAttachment>,
}

/// То, что хаб сам выводит из разговора по разрезу.
struct Derived {
    excerpt: String,
    truncated: bool,
    git: GitSummary,
    hidden_items: i64,
}

#[derive(sqlx::FromRow)]
struct AnchorRow {
    command_id: Uuid,
    content: Value,
    state: String,
    feed_seq: Option<i64>,
    owners: bool,
    rewound: bool,
}

async fn anchor_row(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Option<Uuid>,
    command_id: Option<Uuid>,
) -> Result<Option<AnchorRow>, sqlx::Error> {
    sqlx::query_as(
        "select command_id,content,state,feed_seq,
                owner_authored and origin is null and not service_note owners,
                canterlot_rewound_input(conversation_id,feed_seq) is not null rewound
           from inputs
          where conversation_id=$1 and (id=$2 or command_id=$3)",
    )
    .bind(conversation_id)
    .bind(input_id)
    .bind(command_id)
    .fetch_optional(conn)
    .await
}

/// Слова владельца во вводе и его вложения: у первого ввода ветки без блока предисловия.
async fn words(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    content: Value,
) -> Result<(String, Vec<AttachmentView>), sqlx::Error> {
    let content: Vec<InputContentBlock> = serde_json::from_value(content)
        .map_err(|_| sqlx::Error::Protocol("invalid stored input content".into()))?;
    let preface = crate::branches::preface_of(conn, conversation_id, input_id)
        .await?
        .is_some();
    let mut texts = Vec::new();
    let mut attachments = Vec::new();
    for block in content {
        match block {
            InputContentBlock::Text { text } => texts.push(text),
            InputContentBlock::Attachment(attachment) => attachments.push(attachment),
        }
    }
    let texts = texts.split_off(usize::from(preface).min(texts.len()));
    let text = crate::branches::without_inline_preface(
        &mut *conn,
        conversation_id,
        input_id,
        texts.join("\n"),
    )
    .await?;
    Ok((text, attachments))
}

async fn cut(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    side: bool,
    input_id: Uuid,
) -> Result<Result<Cut, RewindRefusal>, RewindError> {
    let chosen = anchor_row(conn, conversation_id, Some(input_id), None)
        .await?
        .ok_or(RewindError::NotFound)?;
    if side {
        return Ok(Err(RewindRefusal::SideChat));
    }
    if !chosen.owners {
        return Ok(Err(RewindRefusal::NotOwnerInput));
    }
    let Some(feed_seq) = chosen.feed_seq.filter(|_| chosen.state == "accepted") else {
        return Ok(Err(RewindRefusal::NotDelivered));
    };
    if chosen.rewound {
        return Ok(Err(RewindRefusal::InputRewound));
    }
    // Влитое в идущий ход своего хода не имеет: разрез уходит на ввод, открывший ход.
    let running: Option<String> = sqlx::query_scalar(
        "select payload->>'expected_running_command_id' from commands
          where conversation_id=$1 and kind='steer_input' and target_command_id=$2
            and last_status='accepted'
          order by created_at desc,id desc limit 1",
    )
    .bind(conversation_id)
    .bind(chosen.command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (own_words, own_attachments) =
        words(conn, conversation_id, input_id, chosen.content).await?;
    let (cut_input_id, from_seq, snapped, restore_text, attachments) = match running {
        None => (input_id, feed_seq, false, own_words, own_attachments),
        Some(running) => {
            let running =
                Uuid::parse_str(&running).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
            let Some(opening) = anchor_row(conn, conversation_id, None, Some(running)).await?
            else {
                return Ok(Err(RewindRefusal::SteerIntoForeignTurn));
            };
            let Some(opening_seq) = opening.feed_seq.filter(|_| opening.owners) else {
                return Ok(Err(RewindRefusal::SteerIntoForeignTurn));
            };
            if opening.rewound {
                return Ok(Err(RewindRefusal::InputRewound));
            }
            let opening_id: Uuid = sqlx::query_scalar("select id from inputs where command_id=$1")
                .bind(running)
                .fetch_one(&mut *conn)
                .await?;
            let (text, mut attachments) =
                words(conn, conversation_id, opening_id, opening.content).await?;
            attachments.extend(own_attachments);
            let restore = [text, own_words]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            (opening_id, opening_seq, true, restore, attachments)
        }
    };
    let ids: Vec<Uuid> = attachments.iter().map(|a| a.attachment_id).collect();
    let owned: HashSet<Uuid> = sqlx::query_scalar(
        "select id from attachments where id=any($1) and conversation_id=$2 and state='ready'",
    )
    .bind(&ids)
    .bind(conversation_id)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    let mut seen = HashSet::new();
    let restore_attachments = attachments
        .into_iter()
        .filter(|a| seen.insert(a.attachment_id))
        .map(|a| RestoreAttachment {
            owned: owned.contains(&a.attachment_id),
            attachment_id: a.attachment_id,
            name: a.name,
            mime: a.mime,
            size: a.size,
            sha256: a.sha256,
            image: a.image,
        })
        .collect();
    Ok(Ok(Cut {
        cut_input_id,
        from_seq,
        snapped,
        restore_text,
        restore_attachments,
    }))
}

/// Коммиты и файлы ходов начиная с разреза.
async fn git_summary(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    from_seq: i64,
) -> Result<GitSummary, sqlx::Error> {
    let runs: Vec<Option<Value>> = sqlx::query_scalar(
        "select r.git from runs r join inputs i on i.command_id=r.input_command_id
          where r.conversation_id=$1 and i.conversation_id=$1 and i.feed_seq>=$2
          order by r.started_at,r.input_command_id",
    )
    .bind(conversation_id)
    .bind(from_seq)
    .fetch_all(conn)
    .await?;
    let mut summary = GitSummary::default();
    let mut shas = HashSet::new();
    let mut paths = HashSet::new();
    for git in runs {
        let Some(git) = git.filter(|git| git["available"] == true) else {
            summary.partial = true;
            continue;
        };
        summary.partial |= git["truncated"] == true;
        for commit in git["commits"].as_array().into_iter().flatten() {
            let Some(sha) = commit["sha"].as_str() else {
                continue;
            };
            if shas.insert(sha.to_owned()) {
                summary.commits.push(GitCommit {
                    sha: sha.to_owned(),
                    subject: commit["subject"].as_str().unwrap_or_default().to_owned(),
                });
            }
        }
        for file in git["files"].as_array().into_iter().flatten() {
            if let Some(path) = file["path"].as_str() {
                paths.insert(path.to_owned());
            }
        }
    }
    summary.files_count = paths.len() as i64;
    Ok(summary)
}

async fn derive(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    from_seq: i64,
) -> Result<Derived, sqlx::Error> {
    // Откат держит очередь, и место разреза уже проверено: скрыть его некому.
    let history = crate::branches::history_before(conn, conversation_id, from_seq)
        .await?
        .unwrap_or_default();
    let (excerpt, truncated) = crate::branches::capped(history);
    let git = git_summary(conn, conversation_id, from_seq).await?;
    let hidden = format!(
        "select (select count(*) from inputs
                  where conversation_id=$1 and feed_seq>=$2 and not service_note
                    and state<>'cancelled'
                    and canterlot_rewound_input(conversation_id,feed_seq) is null)
              + (select count(*) from blocks
                  where conversation_id=$1 and created_seq>=$2 and kind='text'
                    and parent_block_id is null and {}
                    and canterlot_rewound_block(block_id) is null)",
        crate::agents::main_agent_filter("agent")
    );
    let hidden_items: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(hidden))
        .bind(conversation_id)
        .bind(from_seq)
        .fetch_one(conn)
        .await?;
    Ok(Derived {
        excerpt,
        truncated,
        git,
        hidden_items,
    })
}

/// Чего в разговоре не должно быть, чтобы откатить.
async fn session_refusal(
    conn: &mut PgConnection,
    queue: &LockedQueue,
) -> Result<Option<RewindRefusal>, sqlx::Error> {
    let id = queue.conversation_id;
    let exists = |sql: &'static str| sqlx::query_scalar::<_, bool>(sql).bind(id);
    if unresolved(conn, id).await? {
        return Ok(Some(RewindRefusal::RewindUnresolved));
    }
    if queue.slot()? != RunSlot::Free
        || executions::turn_in_progress(conn, id).await?
        || exists(
            "select exists(select 1 from executions where conversation_id=$1 and wake_turn
               and state in ('created','starting','running','stopping'))",
        )
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(Some(RewindRefusal::TurnRunning));
    }
    if exists(
        "select exists(select 1 from inputs where conversation_id=$1 and not service_note
           and state in ('queued','dispatched','on_machine','transmitting'))",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(Some(RewindRefusal::QueueNotEmpty));
    }
    if queue
        .pause_reasons
        .0
        .iter()
        .any(|reason| matches!(reason, PauseReason::UnconfirmedDelivery { .. }))
    {
        return Ok(Some(RewindRefusal::UnconfirmedDelivery));
    }
    if queue
        .hold_reasons
        .0
        .contains(&HoldReason::ContextMaintenance)
        || exists(
            "select exists(
               select 1 from compactions c join executions e on e.id=c.execution_id
                where c.conversation_id=$1 and c.finished_at is null
                  and e.state in ('created','starting','running','stopping')
               union all
               select 1 from commands c join executions e on e.id=c.execution_id
                where c.conversation_id=$1 and c.kind='compact_session'
                  and c.delivery_state<>'completed'
                  and e.state in ('created','starting','running','stopping'))",
        )
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(Some(RewindRefusal::CompactionOpen));
    }
    // Переданную или переданную и ещё не отчитавшуюся команду не отозвать: она начала бы
    // ход прежнего CLI уже после отметки отката. Неотправленные откат гасит сам.
    if exists(
        "select exists(select 1 from commands c join executions e on e.id=c.execution_id
           where c.conversation_id=$1
             and c.kind in ('goal_command','deliver_decision','steer_input')
             and c.delivery_state<>'completed'
             and (c.dispatch_claimed_at is not null or c.delivery_state='stored_on_machine')
             and e.state in ('created','starting','running','stopping'))",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(Some(RewindRefusal::CommandInFlight));
    }
    if exists(
        "select exists(select 1 from secret_requests where conversation_id=$1
           and state in ('open','lost'))",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(Some(RewindRefusal::SecretRequestOpen));
    }
    // Строка задачи умершего процесса остаётся `running` навсегда: считается только живая.
    if exists(
        "select exists(
           select 1 from background_tasks t join executions e on e.id=t.execution_id
            where t.conversation_id=$1 and t.state='running'
              and e.state in ('created','starting','running','stopping')
           union all
           select 1 from conversation_derived d
            where d.conversation_id=$1
              and coalesce((d.activity_evidence->>'background_work')::int,0)>0
              and exists(select 1 from executions e where e.conversation_id=$1
                          and e.state in ('created','starting','running','stopping')))",
    )
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(Some(RewindRefusal::BackgroundWork));
    }
    if !startable(conn, queue).await? {
        return Ok(Some(RewindRefusal::NotStartable));
    }
    Ok(None)
}

/// Те же условия, при которых работает «Возобновить».
async fn startable(conn: &mut PgConnection, queue: &LockedQueue) -> Result<bool, sqlx::Error> {
    if queue.closed {
        return Ok(false);
    }
    let row = sqlx::query(
        "select c.harness,c.worktree,m.role,
                exists(select 1 from machine_credentials k where k.machine_id=m.id)
                and not exists(select 1 from machine_credentials k
                                where k.machine_id=m.id and k.revoked_at is null) revoked,
                exists(select 1 from executions e
                        where e.conversation_id=c.id and e.state='owner_lost') lost
           from conversations c join machines m on m.id=c.machine_id
          where c.id=$1 and c.trashed_at is null",
    )
    .bind(queue.conversation_id)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else { return Ok(false) };
    let worktree: Option<Value> = row.try_get("worktree")?;
    Ok(
        row.try_get::<String, _>("harness")? != crate::session_tools::cloud_propose::SYSTEM_HARNESS
            && row.try_get::<String, _>("role")? != crate::machines::ROLE_RUNNER
            && !row.try_get::<bool, _>("revoked")?
            && !row.try_get::<bool, _>("lost")?
            && !worktree.as_ref().is_some_and(executions::worktree_gone),
    )
}

/// `Some(true)` — боковой чат; `None` — разговора владельца нет.
async fn side_chat(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<bool, RewindError> {
    sqlx::query_scalar(
        "select side_of is not null from conversations
          where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(conn)
    .await?
    .ok_or(RewindError::NotFound)
}

pub async fn preview(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<RewindPreview, RewindError> {
    let side = side_chat(conn, owner_id, conversation_id).await?;
    let queue: LockedQueue = sqlx::query_as("select * from queue_state where conversation_id=$1")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    let head = events::boundary(
        conn,
        &Scope::Conversation {
            id: conversation_id,
        },
    )
    .await?;
    let mut preview = RewindPreview {
        cut_input_id: None,
        snapped: false,
        restore_text: String::new(),
        restore_attachments: Vec::new(),
        hidden_items: 0,
        git: GitSummary::default(),
        excerpt_bytes: 0,
        truncated: false,
        head_seq: head.to_string(),
        available: false,
        unavailable_reason: None,
    };
    match cut(conn, conversation_id, side, input_id).await? {
        Err(refusal) => preview.unavailable_reason = Some(refusal),
        Ok(cut) => {
            let derived = derive(conn, conversation_id, cut.from_seq).await?;
            preview.unavailable_reason = session_refusal(conn, &queue).await?;
            preview.cut_input_id = Some(cut.cut_input_id);
            preview.snapped = cut.snapped;
            preview.restore_text = cut.restore_text;
            preview.restore_attachments = cut.restore_attachments;
            preview.hidden_items = derived.hidden_items;
            preview.git = derived.git;
            preview.excerpt_bytes = derived.excerpt.len() as i64;
            preview.truncated = derived.truncated;
        }
    }
    preview.available = preview.unavailable_reason.is_none();
    Ok(preview)
}

pub async fn create(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    key: &str,
    request: CreateRewind,
    correlation_id: Uuid,
) -> Result<RewindDetail, RewindError> {
    side_chat(&mut *pool.acquire().await?, owner_id, conversation_id).await?;
    let hashed = json!({"conversation_id": conversation_id, "input_id": request.input_id,
        "expected_head_seq": request.expected_head_seq});
    let created = idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        OPERATION,
        &hashed,
        Some(conversation_id),
        move |conn| {
            Box::pin(async move {
                create_in_tx(conn, owner_id, conversation_id, request, correlation_id).await
            })
        },
    )
    .await?
    .value;
    detail(
        &mut *pool.acquire().await?,
        owner_id,
        conversation_id,
        created.id,
    )
    .await
}

async fn create_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    request: CreateRewind,
    correlation_id: Uuid,
) -> Result<Created, RewindError> {
    // Порядок блокировок хаба: строка провайдера (её берёт старт), очередь, разговор.
    executions::share_provider_in_tx(conn, owner_id, conversation_id).await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(RewindError::NotFound)?;
    // Строка разговора сериализует откат с новым запросом секрета.
    lock_row(conn, conversation_id).await?;
    // Защищённая копия откатом не переписывается: её обычный путь закрыт целиком.
    if crate::guarded_copy::is_guarded_in_tx(conn, conversation_id).await? {
        return Err(RewindError::Refused(RewindRefusal::NotStartable));
    }
    let side = side_chat(conn, owner_id, conversation_id).await?;
    let cut = cut(conn, conversation_id, side, request.input_id)
        .await?
        .map_err(RewindError::Refused)?;
    if let Some(refusal) = session_refusal(conn, &queue).await? {
        return Err(RewindError::Refused(refusal));
    }
    // Под замком счётчика голову не сдвинет никто, пока строка отката не встанет в ленту.
    let scope = Scope::Conversation {
        id: conversation_id,
    };
    events::lock_scope(conn, &scope).await?;
    if events::boundary(conn, &scope).await?.to_string() != request.expected_head_seq {
        return Err(RewindError::Stale);
    }
    let derived = derive(conn, conversation_id, cut.from_seq).await?;
    let fence: i64 = sqlx::query_scalar(
        "select coalesce(max(generation),0) from executions where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    // До строки отката: ввод, из которого взято автоматическое название.
    let title_source: Option<i64> = sqlx::query_scalar(
        "select i.feed_seq from inputs i join conversations c on c.id=i.conversation_id
          where i.conversation_id=$1 and c.title_source='auto' and not i.service_note
            and i.feed_seq is not null
            and canterlot_rewound_input(i.conversation_id,i.feed_seq) is null
          order by i.input_seq limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let id = Uuid::now_v7();
    let event = append(
        conn,
        conversation_id,
        "session_rewound",
        json!({
            "id": id,
            "input_id": request.input_id,
            "cut_input_id": cut.cut_input_id,
            "from_seq": cut.from_seq.to_string(),
            "state": RewindState::Pending,
            "hidden_items": derived.hidden_items,
            "excerpt_bytes": derived.excerpt.len(),
            "truncated": derived.truncated,
            "git_summary": derived.git,
            "restore_text_bytes": cut.restore_text.len(),
            "restore_attachments": cut.restore_attachments,
        }),
        correlation_id,
    )
    .await?;
    sqlx::query(
        "insert into conversation_rewinds
           (id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,hidden_items,
            excerpt,truncated,git_summary,restore_text,restore_attachments,state,created_seq,created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'pending',$13,$14)",
    )
    .bind(id)
    .bind(conversation_id)
    .bind(request.input_id)
    .bind(cut.cut_input_id)
    .bind(cut.from_seq)
    .bind(fence)
    .bind(derived.hidden_items)
    .bind(&derived.excerpt)
    .bind(derived.truncated)
    .bind(Json(&derived.git))
    .bind(&cut.restore_text)
    .bind(Json(&cut.restore_attachments))
    .bind(event.scope_seq)
    .bind(event.committed_at)
    .execute(&mut *conn)
    .await?;
    if title_source.is_some_and(|seq| seq >= cut.from_seq) {
        retitle(conn, owner_id, conversation_id, id, correlation_id).await?;
    }
    // Подсказка следующего сообщения взята из откаченного.
    crate::prompt_suggestions::clear_in_tx(conn, conversation_id, correlation_id).await?;

    // Паузы объясняли прежний процесс и его родную сессию: их больше не будет.
    let paused = queue.pause_reasons.0.len();
    queue.pause_reasons.0.retain(|reason| {
        !matches!(
            reason,
            PauseReason::UserStop
                | PauseReason::Hibernated
                | PauseReason::ProcessExited
                | PauseReason::FatalError
                | PauseReason::SessionStuck { .. }
                | PauseReason::RepeatedFailure
                | PauseReason::ContextExhausted { .. }
        )
    });
    let resumed = paused != queue.pause_reasons.0.len();
    crate::delivery::repeated_failure::reset_streak_in_tx(conn, &mut queue).await?;
    let live = executions::live(&mut *conn, conversation_id).await?;
    if let Some((execution_id, generation, state)) = live {
        retire(conn, &mut queue, (execution_id, generation, state), REWOUND).await?;
    }
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, live.map(|(id, _, _)| id), correlation_id)
        .await?;
    if resumed {
        append(
            conn,
            conversation_id,
            if queue.pause_reasons.0.is_empty() {
                "queue_resumed"
            } else {
                "queue_paused"
            },
            json!({"pause_reasons": queue.pause_reasons.0}),
            correlation_id,
        )
        .await?;
    }
    if live.is_none() {
        match executions::start_held_in_tx(conn, owner_id, conversation_id, correlation_id).await {
            Ok(_) => {}
            Err(ExecutionError::Db(error)) => return Err(error.into()),
            Err(ExecutionError::ProviderBusy) => return Err(RewindError::ProviderBusy),
            Err(_) => return Err(RewindError::Refused(RewindRefusal::NotStartable)),
        }
    }
    Ok(Created { id })
}

/// Название из откаченного сообщения агент видел бы в списке сессий и в поиске: берётся
/// первое видимое сообщение владельца, а без него — «Новая сессия».
async fn retitle(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    rewind_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let previous: String = sqlx::query_scalar("select title from conversations where id=$1")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    let first: Option<(Uuid, Value)> = sqlx::query_as(
        "select id,content from inputs
          where conversation_id=$1 and owner_authored and feed_seq is not null
            and canterlot_rewound_input(conversation_id,feed_seq) is null
          order by input_seq limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let text = match first {
        Some((input_id, content)) => words(conn, conversation_id, input_id, content).await?.0,
        None => String::new(),
    };
    // Без слов (видимых сообщений нет или это одно вложение) название даст следующее.
    let pending = text.trim().is_empty();
    let text = [crate::delivery::ContentBlock::Text { text }];
    if !crate::conversations::auto_title_in_tx(conn, owner_id, conversation_id, &text).await? {
        return Ok(());
    }
    sqlx::query(
        "update conversation_rewinds r set previous_title=$2,replaced_title=c.title,title_pending=$3
           from conversations c where r.id=$1 and c.id=r.conversation_id",
    )
    .bind(rewind_id)
    .bind(previous)
    .bind(pending)
    .execute(&mut *conn)
    .await?;
    crate::conversations::emit_attributes(conn, owner_id, conversation_id, correlation_id).await
}

/// Первое сообщение владельца со словами после отката, не оставившего видимых, даёт название.
/// Заданное владельцем название сильнее.
pub(crate) async fn name_after_rewind_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    content: &[crate::delivery::ContentBlock],
) -> Result<bool, sqlx::Error> {
    let wordless = !content.iter().any(|block| {
        matches!(block, crate::delivery::ContentBlock::Text { text } if !text.trim().is_empty())
    });
    if wordless {
        return Ok(false);
    }
    let rewinds: Vec<Uuid> = sqlx::query_scalar(
        "update conversation_rewinds set title_pending=false
          where conversation_id=$1 and title_pending and state<>'undone' returning id",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    if rewinds.is_empty()
        || !crate::conversations::auto_title_in_tx(conn, owner_id, conversation_id, content).await?
    {
        return Ok(false);
    }
    // Отмена возвращает прежнее название и поверх этого.
    sqlx::query(
        "update conversation_rewinds r set replaced_title=c.title
           from conversations c where r.id=any($1) and c.id=r.conversation_id",
    )
    .bind(&rewinds)
    .execute(conn)
    .await?;
    Ok(true)
}

async fn append(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    kind: &'static str,
    payload: Value,
    correlation_id: Uuid,
) -> Result<events::StoredEvent, sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind,
            conversation_id: Some(conversation_id),
            execution_id: None,
            payload,
            correlation_id,
        },
    )
    .await
}

/// Отгородить живое исполнение и заказать ему штатную остановку. Это не остановка
/// владельцем: ожидающие запуски и секреты она не трогает. Всё, что ещё не ушло воркеру и
/// заставило бы модель работать, гасится.
async fn retire(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    (execution_id, generation, state): (Uuid, i64, ExecutionState),
    reason: &'static str,
) -> Result<(), sqlx::Error> {
    sqlx::query("update executions set retired_reason=coalesce(retired_reason,$2) where id=$1")
        .bind(execution_id)
        .bind(reason)
        .execute(&mut *conn)
        .await?;
    if !queue.hold_reasons.0.contains(&HoldReason::RewindRetiring) {
        queue.hold_reasons.0.push(HoldReason::RewindRetiring);
    }
    sqlx::query(
        "update commands set delivery_state='completed',completed_at=coalesce(completed_at,now()),
                result=jsonb_build_object('status','superseded')
          where execution_id=$1 and kind in ('goal_command','deliver_decision','compact_session')
            and delivery_state='pending' and dispatch_claimed_at is null",
    )
    .bind(execution_id)
    .execute(&mut *conn)
    .await?;
    // У потерянного исполнения сопровождения нет: команда остановки до него не дойдёт.
    if state == ExecutionState::OwnerLost {
        return Ok(());
    }
    let machine_id: Option<Uuid> = sqlx::query_scalar(
        "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                               kind,payload,delivery_state)
         select $1,machine_id,id,$3,$4,'stop_execution',$5,'pending' from conversations
          where id=$2 and not exists(select 1 from commands
                 where execution_id=$3 and kind='stop_execution' and delivery_state<>'completed')
         returning machine_id",
    )
    .bind(Uuid::now_v7())
    .bind(queue.conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(json!({"force": false, "reason": reason}))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(machine_id) = machine_id {
        crate::delivery::control::notify_outbox(conn, machine_id).await?;
    }
    Ok(())
}

/// Отмена отката, пока приставка не ушла агенту. Повтор отменённого ничего не меняет.
pub async fn undo(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    rewind_id: Uuid,
    key: &str,
    correlation_id: Uuid,
) -> Result<RewindDetail, RewindError> {
    side_chat(&mut *pool.acquire().await?, owner_id, conversation_id).await?;
    let hashed = json!({"conversation_id": conversation_id, "rewind_id": rewind_id});
    idempotency::run_in_tx(
        pool,
        owner_id,
        key,
        UNDO_OPERATION,
        &hashed,
        Some(conversation_id),
        move |conn| {
            Box::pin(async move {
                undo_in_tx(conn, owner_id, conversation_id, rewind_id, correlation_id).await
            })
        },
    )
    .await?;
    detail(
        &mut *pool.acquire().await?,
        owner_id,
        conversation_id,
        rewind_id,
    )
    .await
}

async fn undo_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    rewind_id: Uuid,
    correlation_id: Uuid,
) -> Result<Created, RewindError> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(RewindError::NotFound)?;
    let (state, fence): (String, i64) = sqlx::query_as(
        "select state,fence_generation from conversation_rewinds
          where id=$1 and conversation_id=$2 for update",
    )
    .bind(rewind_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(RewindError::NotFound)?;
    match RewindState::parse(&state)? {
        RewindState::Undone => return Ok(Created { id: rewind_id }),
        RewindState::Dispatched | RewindState::Seeded => return Err(RewindError::Dispatched),
        RewindState::Pending => {}
    }
    // Строка разговора раньше первого события: переход секрета держит её и потом пишет своё.
    lock_row(conn, conversation_id).await?;
    sqlx::query(
        "update conversation_rewinds set state='undone',undone_at=clock_timestamp() where id=$1",
    )
    .bind(rewind_id)
    .execute(&mut *conn)
    .await?;
    append(
        conn,
        conversation_id,
        "rewind_updated",
        json!({"id": rewind_id, "state": RewindState::Undone}),
        correlation_id,
    )
    .await?;
    // Название возвращается, только если владелец с тех пор не задал своё.
    let restored = sqlx::query(
        "update conversations c set title=r.previous_title,updated_at=clock_timestamp()
           from conversation_rewinds r
          where r.id=$1 and c.id=r.conversation_id and c.title_source='auto'
            and r.previous_title is not null and c.title=r.replaced_title",
    )
    .bind(rewind_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if restored > 0 {
        crate::conversations::emit_attributes(conn, owner_id, conversation_id, correlation_id)
            .await?;
    }
    // Свежее исполнение без истории вводу не годится: оно гаснет, а после него обычное
    // возобновление продолжит прежнюю родную сессию.
    if let Some((execution_id, generation, state)) =
        executions::live(&mut *conn, conversation_id).await?
        && generation > fence
    {
        retire(
            conn,
            &mut queue,
            (execution_id, generation, state),
            REWIND_UNDONE,
        )
        .await?;
        let slot = queue.slot()?;
        queue
            .save(conn, &slot, Some(execution_id), correlation_id)
            .await?;
    }
    Ok(Created { id: rewind_id })
}

/// Кому нужен следующий запуск после конца этого исполнения: пока откат ждёт свежую сессию
/// (или отменённый откат — прежнюю), а позже него никого нет. Остановка владельцем сильнее.
const RESTART_SQL: &str = "select c.id,c.owner_id,
        q.closed or q.pause_reasons @> '[{\"reason\":\"user_stop\"}]'::jsonb
   from executions e
   join conversations c on c.id=e.conversation_id
   join queue_state q on q.conversation_id=c.id
  where e.id=$1 and c.trashed_at is null
    and (e.retired_reason is not null
         or exists(select 1 from conversation_rewinds r
                    where r.conversation_id=c.id and r.state in ('pending','dispatched')
                      and r.fence_generation>=e.generation))
    and not exists(select 1 from executions n
                    where n.conversation_id=c.id and n.generation>e.generation)";

/// Отгороженное исполнение кончилось: хаб запускает следующее сам. Вызывающий держит
/// очередь, а строка провайдера берётся раньше неё, поэтому здесь она не ждётся: занятая
/// откладывает запуск на отдельную транзакцию ([`run_deferred_restarts`]).
pub(crate) async fn on_execution_ended_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let found: Option<(Uuid, Uuid, bool)> = sqlx::query_as(RESTART_SQL)
        .bind(execution_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((conversation_id, owner_id, stopped)) = found else {
        return Ok(());
    };
    if stopped {
        return Ok(());
    }
    restart_in_tx(
        conn,
        owner_id,
        conversation_id,
        execution_id,
        correlation_id,
    )
    .await
}

/// Следующий запуск после `execution_id`. Вызывающий держит очередь, поэтому занятая строка
/// пары не ждётся: запуск отмечается отложенным.
async fn restart_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    match executions::start_held_in_tx(conn, owner_id, conversation_id, correlation_id).await {
        Ok(_) | Err(ExecutionError::AlreadyLive { .. }) => Ok(()),
        Err(ExecutionError::Db(error)) => Err(error),
        Err(ExecutionError::ProviderBusy) => {
            sqlx::query("update executions set restart_due=true where id=$1")
                .bind(execution_id)
                .execute(conn)
                .await?;
            Ok(())
        }
        // Поднять можно не всегда: старт отказывает раньше, чем что-либо меняет, и сессия
        // остаётся остановленной до «Возобновить».
        Err(refused) => {
            tracing::warn!(
                conversation_id = %conversation_id,
                reason = %refused,
                "restart after rewind refused"
            );
            Ok(())
        }
    }
}

/// Отложенные запуски: своя транзакция в общем порядке блокировок — строка провайдера,
/// затем очередь. Сюда попадают конец отгороженного исполнения и пробуждение вводом
/// ([`crate::hibernate::wake_in_tx`]). Условия проверяются заново: за это время сессию могли
/// запустить или остановить.
pub async fn run_deferred_restarts(pool: &PgPool) -> Result<(), sqlx::Error> {
    let due: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "select e.id,c.id,c.owner_id from executions e
           join conversations c on c.id=e.conversation_id where e.restart_due order by e.id",
    )
    .fetch_all(pool)
    .await?;
    let mut failed = None;
    for (execution_id, conversation_id, owner_id) in due {
        let outcome = crate::db::in_tx::<(), sqlx::Error, _>(pool, move |conn| {
            Box::pin(async move {
                executions::share_provider_in_tx(conn, owner_id, conversation_id).await?;
                sqlx::query(
                    "select conversation_id from queue_state where conversation_id=$1 for update",
                )
                .bind(conversation_id)
                .execute(&mut *conn)
                .await?;
                let claimed = sqlx::query(
                    "update executions set restart_due=false where id=$1 and restart_due",
                )
                .bind(execution_id)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                let found: Option<(Uuid, Uuid, bool)> = sqlx::query_as(RESTART_SQL)
                    .bind(execution_id)
                    .fetch_optional(&mut *conn)
                    .await?;
                match found {
                    _ if claimed != 1 => {}
                    Some((_, _, false)) => {
                        restart_in_tx(
                            conn,
                            owner_id,
                            conversation_id,
                            execution_id,
                            Uuid::now_v7(),
                        )
                        .await?;
                    }
                    // Остановку владельцем отложенный запуск не отменяет.
                    Some(_) => {}
                    // Не откат: отложено пробуждение, оно само проверит, будить ли ещё.
                    None => {
                        crate::hibernate::wake_in_tx(conn, conversation_id, Uuid::now_v7()).await?;
                    }
                }
                Ok(())
            })
        })
        .await;
        // Отказ одного разговора не лишает запуска остальных: он повторится следующим обходом.
        if let Err(error) = outcome {
            failed.get_or_insert(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Факты git одной фразой приставки; пусто, когда говорить не о чем.
fn git_sentence(git: &GitSummary) -> String {
    let mut parts = Vec::new();
    if !git.commits.is_empty() {
        let mut named: Vec<String> = git
            .commits
            .iter()
            .take(PREFACE_COMMITS)
            .map(|commit| {
                let sha: String = commit.sha.chars().take(10).collect();
                let subject: String = commit.subject.chars().take(PREFACE_SUBJECT_CHARS).collect();
                format!("{sha} «{subject}»")
            })
            .collect();
        if git.commits.len() > PREFACE_COMMITS {
            named.push(format!("и ещё {}", git.commits.len() - PREFACE_COMMITS));
        }
        parts.push(format!(
            "После точки отката были коммиты: {}.",
            named.join(", ")
        ));
    }
    if git.files_count > 0 {
        parts.push(format!("Изменено файлов: {}.", git.files_count));
    }
    if git.partial {
        parts.push("Сведения о git неполные.".to_owned());
    }
    parts.join(" ")
}

/// Хвост истории не длиннее `budget` байт, с начала строки, если она недалеко.
fn tail(excerpt: &str, budget: usize) -> String {
    if excerpt.len() <= budget {
        return excerpt.trim_end().to_owned();
    }
    let keep = budget.saturating_sub(TRIMMED.len() + 2);
    let mut start = excerpt.len() - keep.min(excerpt.len());
    while !excerpt.is_char_boundary(start) {
        start += 1;
    }
    if let Some(end) = excerpt[start..].find('\n').filter(|end| *end < 4096) {
        start += end + 1;
    }
    let tail = excerpt[start..].trim_end();
    if tail.is_empty() {
        TRIMMED.to_owned()
    } else {
        format!("{TRIMMED}\n\n{tail}")
    }
}

/// История, которая ляжет в приставку при таком месте под неё; пусто, если до точки отката
/// сообщений не было.
fn history_part(excerpt: &str, budget: usize) -> String {
    if excerpt.is_empty() {
        String::new()
    } else {
        tail(excerpt, budget)
    }
}

fn preface(history: &str, git: Option<&GitSummary>) -> String {
    let history = if history.is_empty() {
        NO_HISTORY
    } else {
        history
    };
    let git = git.map(git_sentence).unwrap_or_default();
    let space = if git.is_empty() { "" } else { " " };
    format!("{PREFACE_INTRO}{space}{git} {PREFACE_OUTRO}\n\n{history}\n\n---\n")
}

/// Команда выдачи с этим payload: насколько она превышает пределы протокола. `None` —
/// не превышает или разобрать её нельзя (такую отклонит отправка).
fn overflow(payload: &Value) -> Option<usize> {
    let command = crate::outbox::to_proto_unbounded(&crate::outbox::CommandRow {
        id: Uuid::nil(),
        machine_id: Uuid::nil(),
        conversation_id: Some(Uuid::nil()),
        execution_id: Some(Uuid::nil()),
        execution_generation: Some(i64::MAX),
        kind: "deliver_input".into(),
        payload: payload.clone(),
        dispatch_attempt: i32::MAX,
    })
    .ok()?;
    match check_deliver_input(&command) {
        Ok(()) => crate::outbox::envelope_bytes(&command)
            .checked_sub(MAX_MESSAGE_BYTES)
            .filter(|over| *over > 0),
        Err(LimitError::InputText { actual }) => Some(actual - MAX_INPUT_TEXT_BYTES),
        Err(LimitError::Message { actual }) => Some(actual - MAX_MESSAGE_BYTES),
        // Прочие пределы приставка и заметки не меняют: сократить нечего.
        Err(_) => Some(MAX_MESSAGE_BYTES),
    }
}

/// Помещается ли команда с таким содержимым: так заметки берутся в оставшееся место.
pub(crate) fn fits_with_content(payload: &Value, content: &Value) -> bool {
    let mut probe = payload.clone();
    probe["content"] = content.clone();
    overflow(&probe).is_none()
}

/// Приставка, с которой окончательный конверт выдачи проходит пределы протокола: история
/// обрезается с начала, а в крайнем случае уходят и факты git. `None` — не помещается и
/// пустая приставка. Вместе с приставкой возвращается вошедшая в неё часть истории.
fn fitting_preface(
    payload: &Value,
    excerpt: &str,
    git: Option<&GitSummary>,
) -> Option<(String, String)> {
    let mut probe = payload.clone();
    let mut budget = excerpt.len();
    let mut git = git;
    loop {
        let history = history_part(excerpt, budget);
        let text = preface(&history, git);
        probe["rewind_preface"] = json!(text);
        let Some(over) = overflow(&probe) else {
            return Some((text, history));
        };
        if budget > TRIMMED.len() {
            budget = budget.min(text.len()).saturating_sub(over + 64);
        } else if git.is_some() {
            git = None;
        } else {
            return None;
        }
    }
}

/// Конверт выдачи без заметок, по которому проверяется, помещаются ли они. Только у разговора
/// с откатом: после него заметки могли отложиться и не должны вытолкнуть следующий ввод за
/// пределы протокола.
pub(crate) async fn notes_envelope(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    command_id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "select c.payload-'rewind_preface'-'rewind_id'-'rewind_excerpt' from commands c
          where c.id=$2 and exists(select 1 from conversation_rewinds r
                                    where r.conversation_id=$1 and r.state<>'undone')",
    )
    .bind(conversation_id)
    .bind(command_id)
    .fetch_optional(conn)
    .await
}

/// Что выдача получила от отката.
pub(crate) enum Preface {
    NotNeeded,
    /// Приставка записана в команду; здесь её payload без заметок.
    Attached(Value),
    /// Ввод и приставка вместе не помещаются: выдачи не будет.
    TooLarge,
}

/// Выдача исполнению: пока откат не засеян, свежая сессия получает историю с каждым вводом,
/// иначе приставки у команды нет. Команда получает собственный текст ввода без заметок:
/// они добавляются после, в оставшееся место.
pub(crate) async fn attach_preface_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    command_id: Uuid,
    generation: i64,
    correlation_id: Uuid,
) -> Result<Preface, sqlx::Error> {
    let rewind: Option<(Uuid, String, String, Option<Json<GitSummary>>)> = sqlx::query_as(
        "select id,state,excerpt,git_summary from conversation_rewinds
          where conversation_id=$1 and state in ('pending','dispatched') and fence_generation<$2",
    )
    .bind(conversation_id)
    .bind(generation)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((rewind_id, state, excerpt, git)) = rewind else {
        sqlx::query(
            "update commands set payload=payload-'rewind_preface'-'rewind_id'-'rewind_excerpt'
              where id=$1 and payload ? 'rewind_id'",
        )
        .bind(command_id)
        .execute(conn)
        .await?;
        return Ok(Preface::NotNeeded);
    };
    let mut payload: Value = sqlx::query_scalar(
        "select jsonb_set(c.payload-'rewind_preface'-'rewind_id'-'rewind_excerpt','{content}',i.content)
           from commands c join inputs i on i.command_id=c.id where c.id=$1",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?;
    let Some((text, history)) = fitting_preface(&payload, &excerpt, git.as_ref().map(|git| &git.0))
    else {
        return Ok(Preface::TooLarge);
    };
    payload["rewind_preface"] = json!(text);
    payload["rewind_excerpt"] = json!(history);
    payload["rewind_id"] = json!(rewind_id);
    sqlx::query("update commands set payload=$2 where id=$1")
        .bind(command_id)
        .bind(&payload)
        .execute(&mut *conn)
        .await?;
    if state == "pending" {
        sqlx::query("update conversation_rewinds set state='dispatched' where id=$1")
            .bind(rewind_id)
            .execute(&mut *conn)
            .await?;
        append(
            conn,
            conversation_id,
            "rewind_updated",
            json!({"id": rewind_id, "state": RewindState::Dispatched}),
            correlation_id,
        )
        .await?;
    }
    Ok(Preface::Attached(payload))
}

/// Агент принял ввод с приставкой: история у свежей сессии есть. Позднее доказательство
/// от исполнения, после которого уже запущено другое, не в счёт: у того истории нет.
pub(crate) async fn on_accepted_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let seeded: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "update conversation_rewinds r set state='seeded',seeded_execution_id=e.id,
                sent_excerpt=c.payload->>'rewind_excerpt'
           from commands c join executions e on e.id=c.execution_id
          where c.id=$1 and c.payload ? 'rewind_id'
            and r.id=(c.payload->>'rewind_id')::uuid and r.conversation_id=c.conversation_id
            and r.state in ('pending','dispatched')
            and not exists(select 1 from executions n
                            where n.conversation_id=c.conversation_id
                              and n.generation>e.generation)
         returning r.id,r.conversation_id,e.id",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((rewind_id, conversation_id, execution_id)) = seeded {
        let shown = views(conn, &[rewind_id]).await?;
        let shown = shown.get(&rewind_id).ok_or(sqlx::Error::RowNotFound)?;
        append(
            conn,
            conversation_id,
            "rewind_updated",
            json!({"id": rewind_id, "state": RewindState::Seeded,
                "seeded_execution_id": execution_id,
                "excerpt_bytes": shown.excerpt_bytes, "truncated": shown.truncated}),
            correlation_id,
        )
        .await?;
    }
    Ok(())
}

const VIEW_SQL: &str =
    "select *,canterlot_rewound_item(conversation_id,created_seq,null) rewound_by
   from conversation_rewinds";

/// История, которую получил агент: из принятой выдачи, а до неё — снятая при откате.
fn shown_excerpt(row: &PgRow) -> Result<String, sqlx::Error> {
    row.try_get::<Option<String>, _>("sent_excerpt")?
        .map_or_else(|| row.try_get("excerpt"), Ok)
}

fn view(row: &PgRow) -> Result<RewindView, sqlx::Error> {
    let shown = shown_excerpt(row)?;
    let cut_further = shown.trim_end() != row.try_get::<&str, _>("excerpt")?.trim_end();
    Ok(RewindView {
        id: row.try_get("id")?,
        input_id: row.try_get("input_id")?,
        cut_input_id: row.try_get("cut_input_id")?,
        from_seq: row.try_get::<i64, _>("from_seq")?.to_string(),
        state: RewindState::parse(row.try_get("state")?)?,
        hidden_items: row.try_get("hidden_items")?,
        excerpt_bytes: shown.len() as i64,
        truncated: row.try_get::<bool, _>("truncated")? || cut_further,
        git_summary: row
            .try_get::<Option<Json<GitSummary>>, _>("git_summary")?
            .map(|git| git.0),
        restore_text_bytes: row.try_get::<&str, _>("restore_text")?.len() as i64,
        restore_attachments: row
            .try_get::<Json<Vec<RestoreAttachment>>, _>("restore_attachments")?
            .0,
        created_seq: row.try_get::<i64, _>("created_seq")?.to_string(),
        created_at: time(row.try_get("created_at")?),
        rewound_by: row.try_get("rewound_by")?,
    })
}

/// Строки откатов страницы ленты одним запросом.
pub(crate) async fn views(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, RewindView>, sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!("{VIEW_SQL} where id=any($1)")))
        .bind(ids)
        .fetch_all(conn)
        .await?
        .iter()
        .map(|row| view(row).map(|view| (view.id, view)))
        .collect()
}

pub async fn detail(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    rewind_id: Uuid,
) -> Result<RewindDetail, RewindError> {
    side_chat(conn, owner_id, conversation_id).await?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{VIEW_SQL} where id=$1 and conversation_id=$2"
    )))
    .bind(rewind_id)
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?
    .ok_or(RewindError::NotFound)?;
    Ok(RewindDetail {
        rewind: view(&row)?,
        excerpt: shown_excerpt(&row)?,
        restore_text: row.try_get("restore_text")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trimmed_preface_keeps_the_end_of_the_history() {
        let excerpt = format!("{}конец", "строка\n".repeat(100));
        let text = preface(&history_part(&excerpt, 200), None);
        assert!(text.contains(TRIMMED) && text.contains("конец\n\n---"));
        assert!(text.len() < PREFACE_INTRO.len() + PREFACE_OUTRO.len() + 300);
        assert!(preface(&history_part("", 0), None).contains(NO_HISTORY));
    }

    #[test]
    fn the_reserve_covers_a_preface_without_history_and_git() {
        assert!(preface(&history_part(&"x".repeat(100), 0), None).len() < PREFACE_RESERVE);
    }

    #[test]
    fn git_facts_are_one_sentence_or_nothing() {
        assert_eq!(git_sentence(&GitSummary::default()), "");
        let git = GitSummary {
            commits: (0..12)
                .map(|n| GitCommit {
                    sha: format!("{n:040}"),
                    subject: "Тема".into(),
                })
                .collect(),
            files_count: 3,
            partial: true,
        };
        let text = git_sentence(&git);
        assert!(text.contains("и ещё 2") && text.contains("Изменено файлов: 3."));
        assert!(text.ends_with("Сведения о git неполные."));
    }
}
