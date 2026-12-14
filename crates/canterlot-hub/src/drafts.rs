//! Черновик поля ввода: одна серверная копия на разговор, общая для устройств владельца.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::events::{self, NewEvent, Scope};

/// Предел текста черновика в байтах UTF-8.
pub const MAX_TEXT_BYTES: usize = 65_536;

/// Предел явной подсказки следующего сообщения в байтах UTF-8.
pub const MAX_SUGGESTION_BYTES: usize = canterlot_proto::limits::MAX_PROMPT_SUGGESTION_BYTES;

/// Предел фразы терминальной метки в основном ответе в байтах UTF-8.
pub const MAX_INLINE_MARKER_BYTES: usize = 512;

/// Проверенная подсказка для вставки в пустое поле ввода.
///
/// Текст — данные владельца: в отладочном выводе только длина.
#[derive(Clone, PartialEq, Eq)]
pub struct SuggestionText(String);

impl SuggestionText {
    pub fn new(text: impl AsRef<str>) -> Result<Self, SuggestionDraftError> {
        let raw = text.as_ref();
        if raw.len() > MAX_SUGGESTION_BYTES {
            return Err(SuggestionDraftError::TooLong);
        }
        if raw.chars().any(is_hidden_char) {
            return Err(SuggestionDraftError::InvalidText);
        }
        let Some(text) = canterlot_proto::limits::bound_prompt_suggestion(raw) else {
            return Err(SuggestionDraftError::InvalidText);
        };
        // Служебная команда начинается с этих префиксов после обрезки краёв.
        if text.starts_with('/') || text.starts_with('!') {
            return Err(SuggestionDraftError::InvalidText);
        }
        Ok(Self(text))
    }

    /// Фраза из терминальной метки основного ответа: одна строка без краевых
    /// пробелов, не длиннее 512 байт, без управления, невидимых и двунаправленных
    /// знаков. Переводы строки и табуляция здесь уже не текст ответа, а разметка.
    pub fn from_marker(text: &str) -> Result<Self, SuggestionDraftError> {
        if text.is_empty() {
            return Err(SuggestionDraftError::InvalidText);
        }
        if text.len() > MAX_INLINE_MARKER_BYTES {
            return Err(SuggestionDraftError::TooLong);
        }
        if text.trim() != text
            || text
                .chars()
                .any(|ch| matches!(ch, '\n' | '\t') || is_hidden_char(ch) || ch == '⟦' || ch == '⟧')
        {
            return Err(SuggestionDraftError::InvalidText);
        }
        Self::new(text)
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn text(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SuggestionText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuggestionText")
            .field("text_bytes", &self.0.len())
            .finish()
    }
}

/// Управляющие и невидимые кодпоинты, которыми можно спрятать команду в поле ввода.
/// Переводы строки и табуляция остаются обычным текстом.
fn is_hidden_char(ch: char) -> bool {
    if matches!(ch, '\n' | '\t') {
        return false;
    }
    ch.is_control()
        || ch == '\u{2800}'
        || matches!(
            ch,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2028}'..='\u{2029}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{ffff}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// Непрозрачное пустое состояние поля: забор последней очистки, привязанный
/// к владельцу и разговору. Номер снаружи не читается и не подделывается.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EmptyDraftState {
    owner_id: Uuid,
    conversation_id: Uuid,
    revision: i64,
}

impl EmptyDraftState {
    /// Номер забора пустого поля: сравнение для явной подстановки, без права записи.
    pub fn revision(&self) -> i64 {
        self.revision
    }
}

impl std::fmt::Debug for EmptyDraftState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmptyDraftState")
    }
}

/// Отказ внутренней вставки подсказки. Текста подсказки в ошибке нет.
#[derive(Debug)]
pub enum SuggestionDraftError {
    /// Вызывающий не открыл транзакцию: замки не доживут до записи.
    Autocommit,
    /// nil-идентификаторы не принимаются.
    InvalidBinding,
    /// Текст пуст, содержит скрытые символы или служебную команду.
    InvalidText,
    /// Текст длиннее предела подсказки.
    TooLong,
    /// Разговор не принадлежит владельцу, удалён, боковой или делегированный.
    NotEligible,
    /// В поле уже есть черновик: подсказка его не перезаписывает.
    NotEmpty,
    /// Поле очищали после наблюдения: прежний забор больше не действует.
    Stale,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for SuggestionDraftError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, ToSchema)]
pub struct DraftView {
    pub text: String,
    pub attachment_ids: Vec<Uuid>,
    pub revision: i64,
    pub updated_at: Option<String>,
}

/// Текст черновика — данные владельца: в отладочном выводе только длина.
impl std::fmt::Debug for DraftView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DraftView")
            .field("text_bytes", &self.text.len())
            .field("attachment_count", &self.attachment_ids.len())
            .field("revision", &self.revision)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutDraft {
    pub text: String,
    #[serde(default)]
    pub attachment_ids: Vec<Uuid>,
    #[serde(default)]
    pub base_revision: i64,
    #[serde(default)]
    pub device_id: Option<String>,
}

#[derive(Debug)]
pub enum DraftError {
    NotFound,
    Invalid,
    TooLong,
    /// Чья-то запись уже продвинула ревизию: клиент получает актуальную копию.
    Conflict(DraftView),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for DraftError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

type DraftRow = (String, Json<Vec<Uuid>>, i64, DateTime<Utc>);

fn view(row: DraftRow) -> DraftView {
    DraftView {
        text: row.0,
        attachment_ids: row.1.0,
        revision: row.2,
        updated_at: Some(crate::conversations::time(row.3)),
    }
}

fn empty() -> DraftView {
    DraftView {
        text: String::new(),
        attachment_ids: Vec::new(),
        revision: 0,
        updated_at: None,
    }
}

/// Готовые вложения разговора: чужие, неготовые и повторы отклоняются.
async fn lock_attachments(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    attachment_ids: &[Uuid],
) -> Result<(), DraftError> {
    if attachment_ids.is_empty() {
        return Ok(());
    }
    crate::attachments::check_ids(attachment_ids).map_err(|_| DraftError::Invalid)?;
    let found: Vec<Uuid> = sqlx::query_scalar(
        "select id from attachments
         where id = any($1) and owner_id=$2 and conversation_id=$3 and state='ready'
         for share",
    )
    .bind(attachment_ids)
    .bind(owner_id)
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    if found.len() != attachment_ids.len() {
        return Err(DraftError::Invalid);
    }
    Ok(())
}

async fn owned(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(
        "select exists(select 1 from conversations where id=$1 and owner_id=$2)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_one(conn)
    .await
}

pub async fn get(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<DraftView, DraftError> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            if !owned(conn, owner_id, conversation_id).await? {
                return Err(DraftError::NotFound);
            }
            let row: Option<DraftRow> = sqlx::query_as(
                "select text, attachment_ids, revision, updated_at from composer_drafts where conversation_id=$1",
            )
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            Ok(row.map(view).unwrap_or_else(empty))
        })
    })
    .await
}

/// Полная замена текста с оптимистической блокировкой по `base_revision`.
///
/// Правила совместимы с уже установленными PWA, которые всегда слали `base_revision` 0:
/// - строки нет — запись принимается с любой базой: нечего защищать;
/// - база равна текущей ревизии — обычная замена;
/// - база 0 означает «базы нет»: непустой черновик при существующей строке даёт
///   конфликт, чтобы давний локальный текст не воскресил удалённый серверный;
///   пустой черновик (пустые `text` и `attachment_ids`) очистку не блокирует;
/// - любое другое расхождение даёт конфликт.
///
/// Конфликт не меняет строку и не публикует `draft_changed`; ответ 409 несёт
/// актуальную копию в `details.draft`. Форма события и успешного ответа не меняется.
pub async fn put(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    body: PutDraft,
    correlation_id: Uuid,
) -> Result<DraftView, DraftError> {
    if body.text.len() > MAX_TEXT_BYTES {
        return Err(DraftError::TooLong);
    }
    let PutDraft {
        text,
        attachment_ids,
        base_revision,
        device_id,
    } = body;
    let empty_draft = text.is_empty() && attachment_ids.is_empty();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            // Строка разговора сериализует записи черновика и удаление разговора.
            let exists: Option<Uuid> =
                sqlx::query_scalar("select id from conversations where id=$1 and owner_id=$2 and trashed_at is null for update")
                    .bind(conversation_id)
                    .bind(owner_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            if exists.is_none() {
                return Err(DraftError::NotFound);
            }
            lock_attachments(conn, owner_id, conversation_id, &attachment_ids).await?;
            // Строка разговора уже закрыта `for update`: ревизия и замена согласованы.
            let current: Option<DraftRow> = sqlx::query_as(
                "select text, attachment_ids, revision, updated_at from composer_drafts where conversation_id=$1",
            )
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            if let Some(row) = current {
                let current = view(row);
                if base_revision != current.revision && !(empty_draft && base_revision == 0) {
                    return Err(DraftError::Conflict(current));
                }
            }
            if empty_draft {
                let removed: Option<i64> = sqlx::query_scalar(
                    "delete from composer_drafts where conversation_id=$1 returning revision",
                )
                .bind(conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some(_) = removed else {
                    return Ok(empty());
                };
                let revision: i64 =
                    sqlx::query_scalar("select nextval('composer_draft_revision_seq')")
                        .fetch_one(&mut *conn)
                        .await?;
                advance_empty_fence(conn, conversation_id, revision).await?;
                publish(
                    conn,
                    conversation_id,
                    revision,
                    "",
                    &[],
                    device_id.as_deref(),
                    correlation_id,
                )
                .await?;
                return Ok(DraftView {
                    text: String::new(),
                    attachment_ids: Vec::new(),
                    revision,
                    updated_at: None,
                });
            }
            let revision: i64 = sqlx::query_scalar("select nextval('composer_draft_revision_seq')")
                .fetch_one(&mut *conn)
                .await?;
            let updated_at: DateTime<Utc> = sqlx::query_scalar(
                "insert into composer_drafts(conversation_id,owner_id,text,attachment_ids,revision,updated_at,device_id)
                 values($1,$2,$3,$4,$5,clock_timestamp(),$6)
                 on conflict (conversation_id) do update
                 set owner_id=excluded.owner_id, text=excluded.text,
                     attachment_ids=excluded.attachment_ids,
                     revision=excluded.revision, updated_at=excluded.updated_at,
                     device_id=excluded.device_id
                 returning updated_at",
            )
            .bind(conversation_id)
            .bind(owner_id)
            .bind(&text)
            .bind(Json(&attachment_ids))
            .bind(revision)
            .bind(device_id.as_deref())
            .fetch_one(&mut *conn)
            .await?;
            publish(
                conn,
                conversation_id,
                revision,
                &text,
                &attachment_ids,
                device_id.as_deref(),
                correlation_id,
            )
            .await?;
            Ok(DraftView {
                text,
                attachment_ids,
                revision,
                updated_at: Some(crate::conversations::time(updated_at)),
            })
        })
    })
    .await
}

/// Удаляет черновик в уже открытой транзакции приёма ввода или планирования.
/// Событие с пустым текстом очищает поле на остальных устройствах. Тот же номер
/// становится забором пустого поля: наблюдение до очистки больше не действительно.
pub async fn clear_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    device_id: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Нет строки — нечего очищать и нечего двигать: пустой путь не жжёт наблюдение.
    let present: bool =
        sqlx::query_scalar("select exists(select 1 from composer_drafts where conversation_id=$1)")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if !present {
        return Ok(());
    }
    // Порядок замков общий с `put`: сначала строка разговора, затем строка черновика.
    // Без него удаление держало бы черновик и ждало разговор, а `put` — наоборот.
    let locked: Option<Uuid> =
        sqlx::query_scalar("select id from conversations where id=$1 for no key update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if locked.is_none() {
        return Ok(());
    }
    let removed: Option<i64> = sqlx::query_scalar(
        "delete from composer_drafts where conversation_id=$1 returning revision",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    if removed.is_none() {
        return Ok(());
    }
    let revision: i64 = sqlx::query_scalar("select nextval('composer_draft_revision_seq')")
        .fetch_one(&mut *conn)
        .await?;
    advance_empty_fence(conn, conversation_id, revision).await?;
    publish(
        conn,
        conversation_id,
        revision,
        "",
        &[],
        device_id,
        correlation_id,
    )
    .await?;
    Ok(())
}

/// Двигает забор пустого поля тем же номером, что уходит в событие очистки.
/// Вызывающий уже держит строку разговора; ключевые поля не меняются.
async fn advance_empty_fence(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    revision: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("update conversations set composer_draft_empty_revision=$2 where id=$1")
        .bind(conversation_id)
        .bind(revision)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Снимок уже проверил владельца и читает черновик в своей транзакции.
pub async fn in_snapshot(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<DraftView>, sqlx::Error> {
    let row: Option<DraftRow> = sqlx::query_as(
        "select text, attachment_ids, revision, updated_at from composer_drafts where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(view))
}

/// Текущее пустое состояние поля для владельца и живого обычного разговора.
///
/// `None` — разговор чужой, удалён, боковой, делегированный или сирота-делегат,
/// либо в поле уже есть хоть какая-то строка. Функция ничего не пишет и не берёт
/// замков: будущая вставка сама перепроверит забор под замком разговора.
pub async fn empty_state_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<Option<EmptyDraftState>, SuggestionDraftError> {
    if !conn.is_in_transaction() {
        return Err(SuggestionDraftError::Autocommit);
    }
    if owner_id.is_nil() || conversation_id.is_nil() {
        return Err(SuggestionDraftError::InvalidBinding);
    }
    let fence: Option<i64> = sqlx::query_scalar(
        "select c.composer_draft_empty_revision
           from conversations c
          where c.id=$1 and c.owner_id=$2
            and c.trashed_at is null and c.side_of is null
            and c.parent_conversation_id is null and c.spawn_depth=0
            and not exists (select 1 from composer_drafts d where d.conversation_id=c.id)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(fence.map(|revision| EmptyDraftState {
        owner_id,
        conversation_id,
        revision,
    }))
}

/// Вставляет явную подсказку как обычный текстовый черновик только в наблюдённое
/// пустое поле того же владельца и разговора.
///
/// Вызывающий обязан в этой же транзакции заново проверить согласие, попытку,
/// активный контекст и модель: функция не даёт на это никаких прав. Замки:
/// вызывающий держит владельца и очередь, функция берёт строку разговора — тот же
/// порядок, что у ввода и очистки. Чужой или устаревший забор, уже занятое поле и
/// неподходящий разговор отказывают без записи и события. Вставка никогда не
/// перезаписывает и не очищает чужой черновик и не повторяется.
pub async fn insert_suggestion_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    expected: EmptyDraftState,
    suggestion: &SuggestionText,
    device_id: Option<&str>,
    correlation_id: Uuid,
) -> Result<DraftView, SuggestionDraftError> {
    if !conn.is_in_transaction() {
        return Err(SuggestionDraftError::Autocommit);
    }
    if owner_id.is_nil() || conversation_id.is_nil() || correlation_id.is_nil() {
        return Err(SuggestionDraftError::InvalidBinding);
    }
    if suggestion.as_str().is_empty() {
        return Err(SuggestionDraftError::InvalidText);
    }
    let fence: Option<i64> = sqlx::query_scalar(
        "select c.composer_draft_empty_revision
           from conversations c
          where c.id=$1 and c.owner_id=$2
            and c.trashed_at is null and c.side_of is null
            and c.parent_conversation_id is null and c.spawn_depth=0
          for update of c",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(fence) = fence else {
        return Err(SuggestionDraftError::NotEligible);
    };
    if fence != expected.revision {
        return Err(SuggestionDraftError::Stale);
    }
    if expected.owner_id != owner_id || expected.conversation_id != conversation_id {
        return Err(SuggestionDraftError::InvalidBinding);
    }
    let occupied: bool =
        sqlx::query_scalar("select exists(select 1 from composer_drafts where conversation_id=$1)")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if occupied {
        return Err(SuggestionDraftError::NotEmpty);
    }
    let revision: i64 = sqlx::query_scalar("select nextval('composer_draft_revision_seq')")
        .fetch_one(&mut *conn)
        .await?;
    // `on conflict do nothing` — страховка от перезаписи, а не путь повтора.
    let updated_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "insert into composer_drafts(conversation_id,owner_id,text,attachment_ids,revision,updated_at,device_id)
         values($1,$2,$3,'[]'::jsonb,$4,clock_timestamp(),null)
         on conflict (conversation_id) do nothing
         returning updated_at",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(suggestion.as_str())
    .bind(revision)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(updated_at) = updated_at else {
        return Err(SuggestionDraftError::NotEmpty);
    };
    publish(
        conn,
        conversation_id,
        revision,
        suggestion.as_str(),
        &[],
        device_id,
        correlation_id,
    )
    .await?;
    Ok(DraftView {
        text: suggestion.0.clone(),
        attachment_ids: Vec::new(),
        revision,
        updated_at: Some(crate::conversations::time(updated_at)),
    })
}

async fn publish(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    revision: i64,
    text: &str,
    attachment_ids: &[Uuid],
    device_id: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "draft_changed",
            conversation_id: Some(conversation_id),
            execution_id: None,
            payload: json!({
                "conversation_id": conversation_id,
                "revision": revision,
                "text": text,
                "attachment_ids": attachment_ids,
                "device_id": device_id,
            }),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}
