//! «Ветка отсюда»: новая сессия продолжает разговор с одного из сообщений владельца.
//!
//! История переносится текстом: сообщения владельца и других сессий, ответы агента и по
//! строке на вызов инструмента, строго до выбранного сообщения. Рассуждения и вывод
//! инструментов теряются.
//! Рабочая копия новая, на коммите хода этого сообщения. У каталога вне git копии нет:
//! ветка работает в том же каталоге. Исходная сессия не меняется.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row, postgres::PgRow};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    config::LimitsConfig,
    conversations::{self, CreateError, Created, NewConversation, WorktreeSource},
    delivery::{ContentBlock, SubmitInput, submit::submit_owner_forwarded_input_in_tx},
    events::{self, NewEvent, Scope},
    executions::ForkRecipe,
    history::{AttachmentView, InputContentBlock},
    session::Registry,
};

/// Предел истории в первом вводе вместе со строкой об опущенном начале.
const EXCERPT_BYTES: usize = 48 * 1024;
/// Запас под строку об опущенном начале и открывающую ограду.
const CUT_HEADER_BYTES: usize = 128;
/// Строка вызова инструмента короче строки ленты не обязана быть, но и целым файлом тоже.
const TOOL_SUMMARY_CHARS: usize = 200;
/// Ветка без сохранённого коммита: воркер берёт текущий HEAD исходного репозитория.
const HEAD: &str = "HEAD";
const SEPARATOR: &str = "Сообщение, с которого начинается ветка:";
/// Первые слова предисловия: по ним узнаётся предисловие, записанное внутри одного блока.
const PREFACE_HEAD: &str = "Это ветка разговора из сессии";
/// Начало строки об опущенной истории: по ней же узнаётся унаследованный обрез.
const CUT_MARK: &str = "_Начало истории опущено";

/// Что ветвить и с какими словами начать новую сессию. Лишние поля (например, история от
/// клиента) молча отбрасываются: хаб собирает её сам.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct BranchFrom {
    pub conversation_id: Uuid,
    /// Сообщение владельца, с которого начинается ветка.
    pub input_id: Uuid,
    /// Текст этого сообщения, возможно исправленный владельцем.
    pub text: String,
    /// Вложения исходной сессии, которые уходят с сообщением.
    #[serde(default)]
    pub attachment_ids: Vec<Uuid>,
}

/// Откуда взят коммит рабочей копии ветки.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BranchBaseSource {
    /// `head_before` хода, ответившего на сообщение.
    Message,
    /// Факта нет: берётся то, на чём исходная сессия стоит сейчас.
    CurrentHead,
    /// Каталог исходной сессии не под git: ветка работает в нём же, без рабочей копии.
    NoGit,
}

impl BranchBaseSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::CurrentHead => "current_head",
            Self::NoGit => "no_git",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "message" => Self::Message,
            "no_git" => Self::NoGit,
            _ => Self::CurrentHead,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct BranchBase {
    /// Коммит хода; `null` у `current_head` — его узнает только машина при создании.
    pub commit: Option<String>,
    pub source: BranchBaseSource,
    /// Ветка git исходной сессии, если та работает в рабочей копии.
    pub branch: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct BranchMessage {
    pub text: String,
    pub attachment_ids: Vec<Uuid>,
    pub attachments: Vec<AttachmentView>,
}

/// Зафиксированный путь старта ветки: нативный форк родной сессии источника или передача
/// истории текстом.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BranchStartPath {
    Native,
    Text,
}

impl BranchStartPath {
    fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Text => "text",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "native" => Self::Native,
            _ => Self::Text,
        }
    }
}

/// Почему ветка не может быть нативной. Пусто у нативной записи.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BranchStartReason {
    /// Агент ветки не Claude Code или не Codex.
    HarnessUnsupported,
    /// Агент ветки отличается от агента источника.
    HarnessDiffers,
    /// Ветка оказалась на другой машине, чем родная сессия источника.
    MachineMismatch,
    /// У сообщения нет точки разреза: это влитый ввод или старый воркер.
    NoCutPoint,
    /// Точка за забором отката: исполнение, принявшее сообщение, знает откаченное.
    ExecutionRewound,
    /// Нужная часть истории лежит внутри вырезаемого ввода (первый ввод текстовой ветки).
    PrefixInsideCut,
    /// Соединение воркера не объявило нативный форк этого харнесса.
    CapabilityMissing,
    /// Точка лежит за границей сжатия контекста Claude Code.
    CompactionBoundary,
    /// Выбранной модели нет в каталоге харнесса.
    ModelUnknown,
    /// В истории до точки есть картинки, а модель их не принимает или это неизвестно.
    MediaIncompatible,
    /// Родную сессию источника не удалось форкнуть до передачи первого ввода.
    ForkFailed,
}

impl BranchStartReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HarnessUnsupported => "harness_unsupported",
            Self::HarnessDiffers => "harness_differs",
            Self::MachineMismatch => "machine_mismatch",
            Self::NoCutPoint => "no_cut_point",
            Self::ExecutionRewound => "execution_rewound",
            Self::PrefixInsideCut => "prefix_inside_cut",
            Self::CapabilityMissing => "capability_missing",
            Self::CompactionBoundary => "compaction_boundary",
            Self::ModelUnknown => "model_unknown",
            Self::MediaIncompatible => "media_incompatible",
            Self::ForkFailed => "fork_failed",
        }
    }
}

/// Решение «нативно или текстом» и рецепт форка, если оно нативное.
pub(crate) struct BranchDecision {
    pub path: BranchStartPath,
    pub reason: Option<BranchStartReason>,
    pub recipe: Option<ForkRecipe>,
}

impl BranchDecision {
    fn text(reason: BranchStartReason) -> Self {
        Self {
            path: BranchStartPath::Text,
            reason: Some(reason),
            recipe: None,
        }
    }
}

/// Что получит ветка, если создать её с этого сообщения.
#[derive(Serialize, ToSchema)]
pub struct BranchPreview {
    pub conversation_id: Uuid,
    pub input_id: Uuid,
    pub title: String,
    pub machine_id: Uuid,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    /// Исходный каталог: его и называет `workdir` запроса создания.
    pub workdir: String,
    pub base: BranchBase,
    pub message: BranchMessage,
    /// История строго до сообщения в Markdown.
    pub excerpt: String,
    pub excerpt_bytes: i64,
    /// Начало истории опущено по пределу размера.
    pub truncated: bool,
    /// Путь старта, пересчитанный для запрошенных агента и модели.
    pub start_path: BranchStartPath,
    /// Причина текстового пути; `null` у нативного.
    pub start_reason: Option<BranchStartReason>,
}

/// Строка ленты: эта сессия — ветка другой.
#[derive(Serialize, ToSchema)]
pub struct BranchView {
    pub id: Uuid,
    /// `null`, когда исходная сессия окончательно удалена.
    pub source_conversation_id: Option<Uuid>,
    pub source_input_id: Option<Uuid>,
    /// Название на момент ветвления; у удалённой исходной сессии пустое.
    pub source_title: String,
    /// Первый ввод этой сессии: в нём предисловие с историей и сообщение.
    pub input_id: Uuid,
    pub base_commit: Option<String>,
    pub base_source: BranchBaseSource,
    pub created_seq: String,
    pub created_at: String,
    /// Откат, скрывший эту запись; пусто у видимой.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewound_by: Option<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub enum BranchError {
    #[error("conversation or input not found")]
    NotFound,
    #[error("side chat cannot be branched")]
    SideChat,
    #[error("input is not the owner's message")]
    NotOwnerInput,
    #[error("input is not delivered yet")]
    NotDelivered,
    #[error("input is rewound")]
    InputRewound,
    #[error("named go conversation cannot be copied")]
    NamedProfile,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

/// Всё, что хаб сам выводит из исходной сессии: и для предпросмотра, и для создания.
struct Derived {
    title: String,
    machine_id: Uuid,
    harness: String,
    model: String,
    effort: String,
    permission_mode: String,
    workdir: String,
    base: BranchBase,
    /// Ревизия для `git worktree add`: коммит, ветка источника или `HEAD`.
    revision: String,
    message: BranchMessage,
    excerpt: String,
    truncated: bool,
}

fn texts(content: &[InputContentBlock]) -> Vec<&str> {
    content
        .iter()
        .filter_map(|block| match block {
            InputContentBlock::Text { text } => Some(text.as_str()),
            InputContentBlock::Attachment(_) => None,
        })
        .collect()
}

fn attachments(content: &[InputContentBlock]) -> Vec<AttachmentView> {
    content
        .iter()
        .filter_map(|block| match block {
            InputContentBlock::Attachment(attachment) => Some(attachment.clone()),
            InputContentBlock::Text { .. } => None,
        })
        .collect()
}

fn stored_content(value: Value) -> Result<Vec<InputContentBlock>, sqlx::Error> {
    serde_json::from_value(value)
        .map_err(|_| sqlx::Error::Protocol("invalid stored input content".into()))
}

/// Что сессия унаследовала, если сама была веткой: её первый ввод в историю идёт не текстом
/// предисловия, а этой историей и словами владельца.
struct Inherited {
    input_id: Uuid,
    excerpt: String,
    /// Путь этой ветки: нативная не держит историю внутри первого ввода.
    start_path: BranchStartPath,
}

async fn inherited(conn: &mut PgConnection, id: Uuid) -> Result<Option<Inherited>, sqlx::Error> {
    let row: Option<(Uuid, String, String)> = sqlx::query_as(
        "select input_id,excerpt,start_path from conversation_branches where conversation_id=$1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|(input_id, excerpt, start_path)| Inherited {
        input_id,
        excerpt,
        start_path: BranchStartPath::parse(&start_path),
    }))
}

/// Это первый ввод ветки в виде, в каком его поставил хаб: предисловие и сообщение двумя
/// блоками. Правка ожидающего ввода сводит его в один блок — тогда агент видел только его.
fn with_preface<'a>(
    id: Uuid,
    content: &[InputContentBlock],
    inherited: Option<&'a Inherited>,
) -> Option<&'a Inherited> {
    inherited.filter(|branch| branch.input_id == id && texts(content).len() > 1)
}

/// Прежняя правка могла записать предисловие и сообщение одним блоком. Срезается только
/// поставленное хабом — по известному хвосту с унаследованной историей; слова владельца,
/// даже повторяющие подводку, остаются целиком.
fn without_preface<'a>(text: &'a str, excerpt: &str) -> &'a str {
    if !text.starts_with(PREFACE_HEAD) {
        return text;
    }
    let tail = preface_tail(excerpt);
    text.find(&tail)
        .map_or(text, |at| text[at + tail.len()..].trim_start_matches('\n'))
}

/// Всё, что в предисловии идёт после названия источника, без завершающего перевода строки.
fn preface_tail(excerpt: &str) -> String {
    let history = if excerpt.is_empty() {
        "_До точки ветвления сообщений не было._"
    } else {
        excerpt.trim_end()
    };
    format!(
        "Ниже история до точки ветвления, дальше — сообщение, с которого ветка начинается.\
         \n\n{history}\n\n---\n\n{SEPARATOR}"
    )
}

/// Слова ввода без предисловия внутри блока: оно бывает только у первого ввода ветки.
pub(crate) async fn without_inline_preface(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    text: String,
) -> Result<String, sqlx::Error> {
    let opening = inherited(conn, conversation_id)
        .await?
        .filter(|branch| branch.input_id == input_id);
    Ok(match opening {
        Some(branch) => without_preface(&text, &branch.excerpt).to_owned(),
        None => text,
    })
}

/// Слова владельца во вводе: у первого ввода ветки без блока предисловия.
fn owner_words(content: &[InputContentBlock], preface: Option<&Inherited>) -> String {
    texts(content)[usize::from(preface.is_some())..].join("\n")
}

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(TOOL_SUMMARY_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// Кто это сказал: подпись записи в истории.
fn speaker(origin: Option<&Value>) -> String {
    let Some(origin) = origin else {
        return "Владелец".to_owned();
    };
    match origin["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
    {
        Some(title) => format!(
            "Сессия «{}»",
            crate::session_tools::origin::clean_title(title)
        ),
        None if origin["sender_deleted"] == true => "Удалённая сессия".to_owned(),
        None => "Другая сессия".to_owned(),
    }
}

/// У письма и задания первая строка служебная: кто это, уже сказано подписью, а слова о
/// рабочей копии получателя к ветке не относятся. У событий хаба первая строка — факт.
fn without_service_line<'a>(origin: Option<&Value>, text: &'a str) -> &'a str {
    let written =
        origin.is_some_and(|origin| matches!(origin["kind"].as_str(), Some("message" | "spawn")));
    if !written || !text.starts_with("[canterlot] ") {
        return text;
    }
    text.split_once("\n\n").map_or(text, |(_, body)| body)
}

/// Сообщения владельца и других сессий, ответы основного агента и строки его вызовов строго
/// до `before`, без откаченного. У ветки впереди унаследованное: оно берётся из записи о
/// ветвлении, виден первый ввод в ленте или скрыт откатом.
///
/// `None` — откат скрыл само место `before`. Это проверяется тем же запросом, что читает
/// историю: откат, зафиксированный после прежних проверок вызывающего, иначе дал бы
/// урезанную историю вместо отказа.
pub(crate) async fn history_before(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    before: i64,
) -> Result<Option<String>, sqlx::Error> {
    let inherited = inherited(&mut *conn, conversation_id).await?;
    let inherited = inherited.as_ref();
    let mut out = String::new();
    // Что унаследовано, говорит запись о ветвлении, а не вид первого ввода: правка могла его
    // переписать, а откат — скрыть.
    if let Some(branch) = inherited.filter(|branch| !branch.excerpt.is_empty()) {
        push_entry(&mut out, branch.excerpt.trim_end(), false);
    }
    // Отклонённый ввод агент не видел. Из вводов не от владельца берутся только те, у которых
    // есть отправитель: бриф, письма и итоги делегатов. Будильники, толчки и заметки самого
    // хаба в историю не входят.
    // Основной агент называется по-разному: у OpenCode и Pi это не `main`.
    let sql = format!(
        "select anchor.rewound, history.*
           from (select canterlot_rewound_input($1, $2) is not null rewound) anchor
           left join (
           select i.feed_seq seq, i.id, 'input' kind, i.content::text body,
                  null::text tool_name, null::text summary, i.origin
             from inputs i
            where i.conversation_id=$1 and i.feed_seq < $2
              and canterlot_rewound_input(i.conversation_id, i.feed_seq) is null
              and (i.origin is null or i.origin->>'from' is not null
                   or i.origin->>'sender_deleted'='true')
              and not i.service_note and i.state <> 'rejected'
           union all
           select b.created_seq, b.block_id, b.kind,
                  case when b.kind='text' then b.content else left(b.content, $3) end,
                  b.tool_name, b.summary, null::jsonb
             from blocks b
            where b.conversation_id=$1 and b.created_seq < $2 and b.parent_block_id is null
              and {}
              and (b.kind='tool_call' or (b.kind='text' and b.state='final'))
              and canterlot_rewound_block(b.block_id) is null
           ) history on not anchor.rewound
          order by history.seq, history.id",
        crate::agents::main_agent_filter("b.agent")
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(conversation_id)
        .bind(before)
        .bind(TOOL_SUMMARY_CHARS as i32 * 4)
        .fetch_all(conn)
        .await?;
    let mut previous_tool = false;
    for row in rows {
        if row.try_get::<bool, _>("rewound")? {
            return Ok(None);
        }
        // Пустая история — одна строка без записи.
        let Some(kind) = row.try_get::<Option<&str>, _>("kind")? else {
            continue;
        };
        let body: String = row.try_get("body")?;
        let tool = kind == "tool_call";
        let entry = match kind {
            "input" => {
                let id: Uuid = row.try_get("id")?;
                let content = stored_content(
                    serde_json::from_str(&body).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
                )?;
                let preface = with_preface(id, &content, inherited);
                let origin: Option<Value> = row.try_get("origin")?;
                let words = owner_words(&content, preface);
                let words = match inherited.filter(|branch| branch.input_id == id) {
                    Some(branch) => without_preface(&words, &branch.excerpt),
                    None => &words,
                };
                let mut entry = format!(
                    "**{}:**\n{}",
                    speaker(origin.as_ref()),
                    without_service_line(origin.as_ref(), words).trim_end()
                );
                let names: Vec<String> = attachments(&content)
                    .into_iter()
                    .map(|attachment| attachment.name)
                    .collect();
                if !names.is_empty() {
                    entry.push_str(&format!("\n(вложения: {})", names.join(", ")));
                }
                entry
            }
            "tool_call" => {
                let name: Option<String> = row.try_get("tool_name")?;
                let summary: Option<String> = row.try_get("summary")?;
                let summary = one_line(
                    summary
                        .as_deref()
                        .filter(|summary| !summary.trim().is_empty())
                        .unwrap_or(&body),
                );
                format!("- `{}` {summary}", name.as_deref().unwrap_or("tool"))
                    .trim_end()
                    .to_owned()
            }
            _ if body.trim().is_empty() => continue,
            _ => format!("**Агент:**\n{}", body.trim_end()),
        };
        push_entry(&mut out, &entry, tool && previous_tool);
        previous_tool = tool;
    }
    Ok(Some(out))
}

/// Строки инструментов идут одним списком, остальное разделяется пустой строкой.
fn push_entry(out: &mut String, entry: &str, joined: bool) {
    if !out.is_empty() {
        out.push_str(if joined { "\n" } else { "\n\n" });
    }
    out.push_str(entry);
}

fn fence_lines(text: &str) -> usize {
    text.lines()
        .filter(|line| line.trim_start().starts_with("```"))
        .count()
}

/// Сверх предела остаётся поздняя часть, а первая строка говорит, сколько опущено.
pub(crate) fn capped(full: String) -> (String, bool) {
    if full.len() <= EXCERPT_BYTES {
        let cut_before = full.starts_with(CUT_MARK);
        return (full, cut_before);
    }
    let mut start = full.len() - (EXCERPT_BYTES - CUT_HEADER_BYTES);
    while !full.is_char_boundary(start) {
        start += 1;
    }
    // С начала строки, если она кончается не слишком далеко.
    if let Some(end) = full[start..].find('\n').filter(|end| *end < 4096) {
        start += end + 1;
    }
    let tail = &full[start..];
    let mut out = format!("{CUT_MARK}: {} КБ._\n\n", start.div_ceil(1024));
    // Обрез внутри блока кода: без открывающей ограды всё после него стало бы кодом.
    if fence_lines(&full[..start]) % 2 == 1 {
        out.push_str("```\n");
    }
    out.push_str(tail);
    (out, true)
}

/// Где сессия работает как git: исходный репозиторий и её ветка, если это рабочая копия.
struct Place {
    workdir: String,
    branch: Option<String>,
}

async fn place(
    conn: &mut PgConnection,
    machine_id: Uuid,
    workdir: String,
    worktree: Option<&Value>,
) -> Result<Place, sqlx::Error> {
    // Сессия может делить чужую копию: тогда её каталог — путь копии другого разговора.
    let worktree = match worktree {
        Some(worktree) => Some(worktree.clone()),
        None => {
            sqlx::query_scalar(
                "select worktree from conversations
                  where machine_id=$1 and worktree->>'path'=$2 limit 1",
            )
            .bind(machine_id)
            .bind(&workdir)
            .fetch_optional(conn)
            .await?
        }
    };
    let Some(worktree) = worktree else {
        return Ok(Place {
            workdir,
            branch: None,
        });
    };
    // Убранная без коммитов копия уносит и ветку.
    let gone = worktree["state"] == "removed" && worktree["branch_kept"] != true;
    Ok(Place {
        workdir: worktree["source_workdir"]
            .as_str()
            .map_or(workdir, str::to_owned),
        branch: worktree["branch"]
            .as_str()
            .filter(|_| !gone)
            .map(str::to_owned),
    })
}

/// Ветка идёт в тот же каталог, только когда git там нет наверняка: своя рабочая копия
/// или хотя бы одни прочитанные факты `runs.git` — это git. Копия, которой git не дался
/// (`worktree_not_git`), или все факты ходов без git — не git. Без ходов и фактов судить
/// нельзя, и остаётся рабочая копия, как раньше.
async fn under_git(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    worktree: Option<&Value>,
) -> Result<bool, sqlx::Error> {
    if let Some(worktree) = worktree {
        return Ok(worktree["detail"] != "worktree_not_git");
    }
    let (read, reported): (i64, i64) = sqlx::query_as(
        "select count(*) filter (where git->>'available'='true'), count(git)
           from runs where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_one(conn)
    .await?;
    Ok(read > 0 || reported == 0)
}

/// Хаб не доверяет воркеру: в `git worktree add` уходит только похожее на хеш.
fn commit_of(git: Option<Value>, key: &str) -> Option<String> {
    let git = git?;
    if git["available"] != true {
        return None;
    }
    git[key]
        .as_str()
        .filter(|sha| {
            matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(str::to_owned)
}

/// `head_before` хода сообщения. Влитое в идущий ход своего хода не имеет: берётся тот,
/// в который оно влито.
async fn message_commit(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    command_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let git: Option<Option<Value>> = sqlx::query_scalar(
        "select git from runs where conversation_id=$1 and input_command_id=coalesce(
           (select input_command_id from runs where input_command_id=$2),
           (select (payload->>'expected_running_command_id')::uuid from commands
             where conversation_id=$1 and kind='steer_input' and target_command_id=$2
             order by created_at desc, id desc limit 1))",
    )
    .bind(conversation_id)
    .bind(command_id)
    .fetch_optional(conn)
    .await?;
    Ok(commit_of(git.flatten(), "head_before"))
}

async fn last_known_head(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let git: Option<Value> = sqlx::query_scalar(
        "select git from runs where conversation_id=$1 and git->>'available'='true'
           and coalesce(git->>'head_after','')<>''
         order by started_at desc, input_command_id desc limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(commit_of(git, "head_after"))
}

/// Харнессы, чей родной форк безопасен на живом источнике (боковые чаты форкают их же).
fn native_harness(harness: &str) -> bool {
    matches!(harness, "claude_code" | "codex")
}

/// Точка разреза, сохранённая квитанцией принятия.
struct CutPoint {
    harness: String,
    native_session_id: String,
    cut: String,
    execution_id: Uuid,
}

async fn cut_point(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<Option<CutPoint>, sqlx::Error> {
    let row: Option<(String, String, String, Uuid)> = sqlx::query_as(
        "select f.harness,f.native_session_id,f.cut,f.execution_id
           from input_fork_cuts f
           join executions e on e.id=f.execution_id
          where f.input_id=$1 and e.conversation_id=$2 and not f.conflicted",
    )
    .bind(input_id)
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    Ok(
        row.map(|(harness, native_session_id, cut, execution_id)| CutPoint {
            harness,
            native_session_id,
            cut,
            execution_id,
        }),
    )
}

/// Принимает ли выбранная модель картинки. `None` — модели нет в каталоге; внутренний
/// `None` — каталог о картинках молчит. Настоящие отчёты воркеров заполняют признак только
/// у харнесса, а у модели оставляют пусто: тогда решает признак харнесса.
async fn model_images(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> Result<Option<Option<bool>>, sqlx::Error> {
    let row: Option<(sqlx::types::Json<Value>, Option<bool>)> = sqlx::query_as(
        "select models,images from machine_harnesses where machine_id=$1 and harness=$2",
    )
    .bind(machine_id)
    .bind(harness)
    .fetch_optional(conn)
    .await?;
    Ok(row.and_then(|(sqlx::types::Json(models), harness_images)| {
        models
            .as_array()?
            .iter()
            .find(|entry| entry["id"] == model)
            .map(|entry| entry["images"].as_bool().or(harness_images))
    }))
}

/// В истории до точки есть картинки: вложения владельца и картинки, которые смотрел агент.
/// Нативная ветка держит унаследованную историю в родной сессии, поэтому у ветки от ветки
/// смотреть надо и историю источника до её первого ввода: своих строк о тех картинках у
/// ребёнка нет. Текстовая ветка несёт историю текстом, без самих картинок.
async fn history_has_images(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    before: i64,
) -> Result<bool, sqlx::Error> {
    history_has_images_from(conn, conversation_id, before, 0).await
}

async fn history_has_images_from(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    before: i64,
    depth: u8,
) -> Result<bool, sqlx::Error> {
    let own: bool = sqlx::query_scalar(
        "select exists(
           select 1 from inputs i,
                       jsonb_array_elements(case when jsonb_typeof(i.content)='array'
                                                 then i.content else '[]'::jsonb end) block
            where i.conversation_id=$1 and i.feed_seq is not null and i.feed_seq < $2
              and block->>'type'='attachment' and block->>'image'='true')
        or exists(
           select 1 from block_media m
            where m.conversation_id=$1 and m.attached_at is not null and m.attached_seq < $2)",
    )
    .bind(conversation_id)
    .bind(before)
    .fetch_one(&mut *conn)
    .await?;
    if own || depth >= 16 {
        return Ok(own);
    }
    let source: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select source_conversation_id,source_input_id from conversation_branches
          where conversation_id=$1 and start_path='native'
            and source_conversation_id is not null and source_input_id is not null",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((source_conversation, source_input)) = source else {
        return Ok(false);
    };
    let source_seq: Option<i64> =
        sqlx::query_scalar("select feed_seq from inputs where id=$1 and conversation_id=$2")
            .bind(source_input)
            .bind(source_conversation)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(source_seq) = source_seq else {
        return Ok(false);
    };
    Box::pin(history_has_images_from(
        conn,
        source_conversation,
        source_seq,
        depth + 1,
    ))
    .await
}

/// У Claude Code сжатие контекста переписало расшифровку: точка до границы больше не
/// разрезается. У Codex сжатие не мешает (проба q8).
async fn compacted_after(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    feed_seq: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from compactions
                        where conversation_id=$1 and ok and created_seq is not null
                          and created_seq > $2)",
    )
    .bind(conversation_id)
    .bind(feed_seq)
    .fetch_one(conn)
    .await
}

/// «Нативно или текстом» по условиям спецификации §2. Харнесс и модель — те, с которыми
/// ветку создают или пересчитывают; возможности — соединения, которое будет исполнять старт.
pub(crate) async fn decide(
    conn: &mut PgConnection,
    source_conversation_id: Uuid,
    source_input_id: Uuid,
    harness: &str,
    model: &str,
    machine_id: Uuid,
    capabilities: &[String],
) -> Result<BranchDecision, sqlx::Error> {
    let source: Option<(Uuid, String)> =
        sqlx::query_as("select machine_id,harness from conversations where id=$1")
            .bind(source_conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((source_machine, source_harness)) = source else {
        return Ok(BranchDecision::text(BranchStartReason::HarnessDiffers));
    };
    if !native_harness(harness) {
        return Ok(BranchDecision::text(BranchStartReason::HarnessUnsupported));
    }
    if harness != source_harness {
        return Ok(BranchDecision::text(BranchStartReason::HarnessDiffers));
    }
    if machine_id != source_machine {
        return Ok(BranchDecision::text(BranchStartReason::MachineMismatch));
    }
    // Возможность соединения, которое будет исполнять старт. Старый воркер её не объявил.
    if !crate::session::supports_fork_at(capabilities, harness) {
        return Ok(BranchDecision::text(BranchStartReason::CapabilityMissing));
    }
    let Some(cut) = cut_point(&mut *conn, source_conversation_id, source_input_id).await? else {
        return Ok(BranchDecision::text(BranchStartReason::NoCutPoint));
    };
    if cut.harness != harness || cut.native_session_id.is_empty() || cut.cut.is_empty() {
        return Ok(BranchDecision::text(BranchStartReason::NoCutPoint));
    }
    // Забор отката — по неотменённому порогу поколения, а не по ленте до N: откат,
    // отмеченный после N, отгораживает исполнение, принявшее N.
    if crate::rewinds::fenced(&mut *conn, cut.execution_id).await? {
        return Ok(BranchDecision::text(BranchStartReason::ExecutionRewound));
    }
    let Some(feed_seq): Option<i64> =
        sqlx::query_scalar("select feed_seq from inputs where id=$1 and conversation_id=$2")
            .bind(source_input_id)
            .bind(source_conversation_id)
            .fetch_optional(&mut *conn)
            .await?
    else {
        return Ok(BranchDecision::text(BranchStartReason::NoCutPoint));
    };
    // Первый ввод текстовой ветки: её унаследованная история лежит внутри этого же ввода.
    let inherited = inherited(&mut *conn, source_conversation_id).await?;
    if inherited.is_some_and(|branch| {
        branch.input_id == source_input_id && branch.start_path == BranchStartPath::Text
    }) {
        return Ok(BranchDecision::text(BranchStartReason::PrefixInsideCut));
    }
    // Ввод, засеявший откат, несёт историю внутри собственного хода: форк перед ходом
    // оставил бы её за точкой. Признак живёт в команде ввода, а не в самой ленте.
    let rewound_into: bool = sqlx::query_scalar(
        "select exists(select 1 from inputs i join commands c on c.id=i.command_id
                        where i.id=$1 and i.conversation_id=$2 and c.payload ? 'rewind_id')",
    )
    .bind(source_input_id)
    .bind(source_conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if rewound_into {
        return Ok(BranchDecision::text(BranchStartReason::PrefixInsideCut));
    }
    let Some(images) = model_images(&mut *conn, machine_id, harness, model).await? else {
        return Ok(BranchDecision::text(BranchStartReason::ModelUnknown));
    };
    if harness == "claude_code"
        && compacted_after(&mut *conn, source_conversation_id, feed_seq).await?
    {
        return Ok(BranchDecision::text(BranchStartReason::CompactionBoundary));
    }
    if images != Some(true)
        && history_has_images(&mut *conn, source_conversation_id, feed_seq).await?
    {
        return Ok(BranchDecision::text(BranchStartReason::MediaIncompatible));
    }
    Ok(BranchDecision {
        path: BranchStartPath::Native,
        reason: None,
        recipe: Some(ForkRecipe {
            harness: harness.to_owned(),
            native_session_id: cut.native_session_id,
            cut: cut.cut,
        }),
    })
}

async fn derive(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<Derived, BranchError> {
    let source = sqlx::query(
        "select machine_id,harness,workdir,worktree,title,model,effort,permission_mode,side_of
           from conversations where id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(BranchError::NotFound)?;
    if source.try_get::<Option<Uuid>, _>("side_of")?.is_some() {
        return Err(BranchError::SideChat);
    }
    let input: PgRow = sqlx::query(
        "select command_id,content,origin,service_note,owner_authored,feed_seq,
                canterlot_rewound_input(conversation_id,feed_seq) is not null rewound
           from inputs where id=$1 and conversation_id=$2",
    )
    .bind(input_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(BranchError::NotFound)?;
    if input.try_get::<Option<Value>, _>("origin")?.is_some()
        || input.try_get::<bool, _>("service_note")?
        || !input.try_get::<bool, _>("owner_authored")?
    {
        return Err(BranchError::NotOwnerInput);
    }
    // Без места в ленте сообщение ещё не часть разговора: «до него» не определено.
    let feed_seq: i64 = input
        .try_get::<Option<i64>, _>("feed_seq")?
        .ok_or(BranchError::NotDelivered)?;
    if input.try_get::<bool, _>("rewound")? {
        return Err(BranchError::InputRewound);
    }

    let content = stored_content(input.try_get("content")?)?;
    let inherited = inherited(&mut *conn, conversation_id).await?;
    let first = with_preface(input_id, &content, inherited.as_ref());
    // С первого сообщения ветки история — та, что она унаследовала.
    let history = match first {
        Some(branch) => branch.excerpt.clone(),
        None => history_before(&mut *conn, conversation_id, feed_seq)
            .await?
            .ok_or(BranchError::InputRewound)?,
    };
    let (excerpt, truncated) = capped(history);
    let message_attachments = attachments(&content);
    let message = BranchMessage {
        text: owner_words(&content, first),
        attachment_ids: message_attachments
            .iter()
            .map(|attachment| attachment.attachment_id)
            .collect(),
        attachments: message_attachments,
    };

    let machine_id: Uuid = source.try_get("machine_id")?;
    let worktree: Option<Value> = source.try_get("worktree")?;
    let place = place(
        &mut *conn,
        machine_id,
        source.try_get("workdir")?,
        worktree.as_ref(),
    )
    .await?;
    let command_id: Uuid = input.try_get("command_id")?;
    let (base, revision) = if !under_git(&mut *conn, conversation_id, worktree.as_ref()).await? {
        (
            BranchBase {
                commit: None,
                source: BranchBaseSource::NoGit,
                branch: None,
            },
            HEAD.to_owned(),
        )
    } else {
        match message_commit(&mut *conn, conversation_id, command_id).await? {
            Some(commit) => (
                BranchBase {
                    commit: Some(commit.clone()),
                    source: BranchBaseSource::Message,
                    branch: place.branch,
                },
                commit,
            ),
            None => {
                let removed = place.branch.is_none() && worktree.is_some();
                // Своя копия убрана вместе с веткой: HEAD репозитория к сессии уже не относится.
                let commit = if removed {
                    last_known_head(&mut *conn, conversation_id).await?
                } else {
                    None
                };
                let revision = commit
                    .clone()
                    .or_else(|| place.branch.clone())
                    .unwrap_or_else(|| HEAD.to_owned());
                (
                    BranchBase {
                        commit,
                        source: BranchBaseSource::CurrentHead,
                        branch: place.branch,
                    },
                    revision,
                )
            }
        }
    };
    Ok(Derived {
        title: source.try_get("title")?,
        machine_id,
        harness: source.try_get("harness")?,
        model: source.try_get("model")?,
        effort: source.try_get("effort")?,
        permission_mode: source.try_get("permission_mode")?,
        workdir: place.workdir,
        base,
        revision,
        message,
        excerpt,
        truncated,
    })
}

pub async fn preview(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    harness: Option<&str>,
    model: Option<&str>,
    capabilities: &[String],
) -> Result<BranchPreview, BranchError> {
    if crate::go_named::is_named_conversation_in_tx(&mut *conn, conversation_id).await? {
        return Err(BranchError::NamedProfile);
    }
    let derived = derive(conn, owner_id, conversation_id, input_id).await?;
    let harness = harness.unwrap_or(&derived.harness);
    let model = model.unwrap_or(&derived.model);
    let decision = decide(
        &mut *conn,
        conversation_id,
        input_id,
        harness,
        model,
        derived.machine_id,
        capabilities,
    )
    .await?;
    Ok(BranchPreview {
        conversation_id,
        input_id,
        title: derived.title,
        machine_id: derived.machine_id,
        harness: derived.harness,
        model: derived.model,
        effort: derived.effort,
        permission_mode: derived.permission_mode,
        workdir: derived.workdir,
        base: derived.base,
        message: derived.message,
        excerpt_bytes: derived.excerpt.len() as i64,
        excerpt: derived.excerpt,
        truncated: derived.truncated,
        start_path: decision.path,
        start_reason: decision.reason,
    })
}

/// Блок предисловия, если это первый ввод ветки в виде двух блоков (см. [`with_preface`]).
pub(crate) async fn preface_of(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select i.content->0->>'text' from inputs i
           join conversation_branches b on b.conversation_id=i.conversation_id and b.input_id=i.id
          where i.id=$2 and i.conversation_id=$1
            and i.content->0->>'type'='text' and i.content->1->>'type'='text'",
    )
    .bind(conversation_id)
    .bind(input_id)
    .fetch_optional(conn)
    .await
}

/// Перепроверка пути перед отправкой старта: возможности и забор отката могли измениться с
/// создания ветки, в том числе при повторной выдаче из очереди. Нативная ветка, переставшая
/// быть возможной, становится текстовой; обратно путь не меняется. Возвращает причину, если
/// старт надо отправить текстом.
pub(crate) async fn revalidate_start_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    capabilities: &[String],
) -> Result<Option<BranchStartReason>, sqlx::Error> {
    let Some(row) = native_branch_start(conn, conversation_id).await? else {
        return Ok(None);
    };
    let decision = decide(
        &mut *conn,
        row.source,
        row.input,
        &row.harness,
        &row.model,
        row.machine_id,
        capabilities,
    )
    .await?;
    let Some(reason) = decision.reason else {
        return Ok(None);
    };
    flip_start_to_text_in_tx(conn, conversation_id, reason).await?;
    Ok(Some(reason))
}

/// Сохранённый старт нативной ветки с источником: без источника перепроверять нечего.
struct NativeStart {
    source: Uuid,
    input: Uuid,
    harness: String,
    model: String,
    machine_id: Uuid,
}

async fn native_branch_start(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NativeStart>, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        source_conversation_id: Option<Uuid>,
        source_input_id: Option<Uuid>,
        start_path: String,
        harness: String,
        model: String,
        machine_id: Uuid,
    }
    let row: Option<Row> = sqlx::query_as(
        "select b.source_conversation_id,b.source_input_id,b.start_path,
                c.harness,c.model,c.machine_id
           from conversation_branches b join conversations c on c.id=b.conversation_id
          where b.conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if BranchStartPath::parse(&row.start_path) != BranchStartPath::Native {
        return Ok(None);
    }
    let (Some(source), Some(input)) = (row.source_conversation_id, row.source_input_id) else {
        return Ok(None);
    };
    Ok(Some(NativeStart {
        source,
        input,
        harness: row.harness,
        model: row.model,
        machine_id: row.machine_id,
    }))
}

/// Путь ветки становится текстовым: рецепт больше не предлагается ни одной выдачей.
async fn flip_start_to_text_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    reason: BranchStartReason,
) -> Result<(), sqlx::Error> {
    // Защищённая копия не становится текстовой задним числом и по отказу форка.
    if crate::guarded_copy::is_guarded_in_tx(conn, conversation_id).await? {
        return Ok(());
    }
    sqlx::query(
        "update conversation_branches
            set start_path='text', start_reason=$2, fork_harness=null,
                fork_native_session_id=null, fork_cut=null
          where conversation_id=$1 and start_path='native'",
    )
    .bind(conversation_id)
    .bind(reason.as_str())
    .execute(&mut *conn)
    .await?;
    sqlx::query("update executions set fork_recipe=null where conversation_id=$1")
        .bind(conversation_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Первый блок первого ввода: предисловие, история и подводка к словам владельца.
fn preface(title: &str, excerpt: &str) -> String {
    let title = crate::session_tools::origin::clean_title(title);
    format!("{PREFACE_HEAD} «{title}». {}\n", preface_tail(excerpt))
}

/// Содержимое первого ввода по зафиксированному пути старта. Нативная ветка несёт только
/// слова владельца и вложения: блок родословной с историей уже есть в родной сессии. У
/// текстовой ветки всё остаётся как раньше. Правка ввода сохраняет блок предисловия первым,
/// поэтому снимается ровно он, а не любой текст.
pub(crate) async fn delivered_content_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    content: Value,
) -> Result<Value, sqlx::Error> {
    let row: Option<(String, String)> = sqlx::query_as(
        "select start_path,preface from conversation_branches
          where conversation_id=$1 and input_id=$2",
    )
    .bind(conversation_id)
    .bind(input_id)
    .fetch_optional(conn)
    .await?;
    let Some((start_path, preface)) = row else {
        return Ok(content);
    };
    if BranchStartPath::parse(&start_path) != BranchStartPath::Native {
        return Ok(content);
    }
    let mut blocks = content.as_array().cloned().unwrap_or_default();
    if let Some(at) = blocks.iter().position(|block| {
        block["type"] == "text" && block["text"].as_str() == Some(preface.as_str())
    }) {
        blocks.remove(at);
    }
    Ok(Value::Array(blocks))
}

/// Родную сессию источника форкнуть не удалось до передачи первого ввода: ветка продолжается
/// текстом. Обновляет путь, убирает рецепт у исполнений и пишет причину в ленту служебной
/// строкой. Строка адресована только владельцу: агенту она не нужна и не должна попасть в
/// следующую передачу. Возвращает `false`, если ветка уже не нативная или разговор удалён:
/// тогда журнал принимает квитанцию без заметки.
pub(crate) async fn fallback_to_text_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    // Защищённая копия текстовой не становится: ни заметки, ни перезапуска.
    // Вызывающие стороны пропускают перезапуск при Ok(false), как у удалённого разговора.
    if crate::guarded_copy::is_guarded_in_tx(conn, conversation_id).await? {
        return Ok(false);
    }
    let owner_id: Option<Uuid> =
        sqlx::query_scalar("select owner_id from conversations where id=$1 and trashed_at is null")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(owner_id) = owner_id else {
        return Ok(false);
    };
    let changed: Option<Uuid> = sqlx::query_scalar(
        "update conversation_branches
            set start_path='text', start_reason=$2, fork_harness=null,
                fork_native_session_id=null, fork_cut=null
          where conversation_id=$1 and start_path='native'
          returning input_id",
    )
    .bind(conversation_id)
    .bind(BranchStartReason::ForkFailed.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    if changed.is_none() {
        return Ok(false);
    }
    sqlx::query("update executions set fork_recipe=null where conversation_id=$1")
        .bind(conversation_id)
        .execute(&mut *conn)
        .await?;
    crate::delivery::submit_service_note_in_tx(
        conn,
        &SubmitInput {
            owner_id,
            conversation_id,
            idempotency_key: format!("branch-fallback-{}", conversation_id.simple()),
            content: vec![ContentBlock::Text {
                text: "_Нативную ветку создать не удалось: родная сессия источника не продолжилась. Ветка продолжена текстом._".to_owned(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id,
            // Карточка владельцу, как у «Ход завис»: в следующую передачу агенту не идёт.
            origin: Some(json!({
                "kind": "event",
                "chain_depth": 0,
                "event": {"kind": "branch_fallback", "branch_fallback": true},
            })),
        },
    )
    .await
    .map_err(|_| sqlx::Error::Protocol("branch fallback note".into()))?;
    Ok(true)
}

/// Первый обычный ввод нативной ветки принят: рецепт форка израсходован. Это не
/// обязательно ввод, ради которого ветку создали: отменённый первый ввод пропускает
/// следующий, и его приём доказывает, что ребёнок уже получил ход. Признак живёт
/// отдельно от недоставки: откат убирает родную сессию ребёнка из продолжения, но
/// рецепт не возвращает.
pub(crate) async fn mark_fork_consumed_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<(), sqlx::Error> {
    // У защищённой копии рецепта обычного пути нет: помечать нечего.
    let guarded: bool = sqlx::query_scalar(
        "select exists(select 1 from guarded_copy_bindings g
                         join commands c on c.conversation_id=g.child_conversation_id
                        where c.id=$1)",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?;
    if guarded {
        return Ok(());
    }
    sqlx::query(
        "update conversation_branches b set fork_consumed=true
           from inputs i
           join commands c on c.id=i.command_id
           join executions e on e.id=c.execution_id
          where c.id=$1 and i.state='accepted'
            and e.conversation_id=b.conversation_id
            and e.fork_recipe is not null
            and b.start_path='native' and not b.fork_consumed",
    )
    .bind(command_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Первый ввод нативной ветки, которая ещё не пережила приём: только у него бывает
/// окончательный отказ форка.
pub(crate) async fn pending_native_first_input_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from conversation_branches
                        where conversation_id=$1 and input_id=$2 and start_path='native')",
    )
    .bind(conversation_id)
    .bind(input_id)
    .fetch_one(conn)
    .await
}

/// Форк не удался до передачи: исполнение закрывается исходом `fork_failed`, а ветка
/// поднимается заново уже текстом. Занятая строка провайдера откладывает запуск, как у
/// повторного запуска после отката. Отменённый ввод нового старта не ждёт.
pub(crate) async fn fail_branch_execution_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    restart: bool,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Защищённая копия не перезапускается текстом после отказа форка.
    if crate::guarded_copy::is_guarded_in_tx(conn, conversation_id).await? {
        return Ok(());
    }
    match crate::executions::set_state_in_tx(
        conn,
        execution_id,
        crate::model::ExecutionState::Failed,
        Some(crate::executions::FORK_FAILED_OUTCOME),
        correlation_id,
    )
    .await
    {
        Ok(()) => {}
        // Исполнение уже закрыто: ветку всё равно поднимаем.
        Err(crate::executions::ExecutionError::InvalidTransition { .. }) => {}
        Err(crate::executions::ExecutionError::Db(error)) => return Err(error),
        Err(_) => {}
    }
    if !restart {
        return Ok(());
    }
    let owner_id: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    match crate::executions::start_held_in_tx(conn, owner_id, conversation_id, correlation_id).await
    {
        Ok(_) | Err(crate::executions::ExecutionError::AlreadyLive { .. }) => {}
        Err(crate::executions::ExecutionError::Db(error)) => return Err(error),
        Err(crate::executions::ExecutionError::ProviderBusy) => {
            sqlx::query("update executions set restart_due=true where id=$1")
                .bind(execution_id)
                .execute(&mut *conn)
                .await?;
        }
        // Поднять текстовую ветку можно не всегда; ввод остаётся в очереди, и владелец
        // увидит причину в ленте.
        Err(refused) => tracing::warn!(
            conversation_id = %conversation_id,
            reason = %refused,
            "branch text fallback restart refused"
        ),
    }
    Ok(())
}

/// Создание ветки в транзакции создания сессии: хаб выводит историю и базу заново, заводит
/// сессию в новой рабочей копии, ставит первый ввод и записывает происхождение.
pub(crate) async fn create_in_tx(
    conn: &mut PgConnection,
    mut req: NewConversation,
    from: BranchFrom,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
) -> Result<Created, CreateError> {
    let owner_id = req.owner_id;
    // Владелец раньше строк разговоров: тот же порядок у создания, удаления и архивации.
    conversations::lock_owner(conn, owner_id).await?;
    // Именованный профиль не переносит историю в другую ветку или вход.
    if crate::go_named::is_named_conversation_in_tx(&mut *conn, from.conversation_id).await? {
        return Err(CreateError::Branch(BranchError::NamedProfile));
    }
    // Текстовый путь от защищённой копии не строится: её префикс не уходит
    // ни в новую ветку, ни в боковую копию обычным путём.
    if crate::guarded_copy::is_guarded_in_tx(conn, from.conversation_id).await? {
        return Err(CreateError::Invalid("guarded_copy"));
    }
    let derived = derive(conn, owner_id, from.conversation_id, from.input_id).await?;
    // Предисловие делает ввод непустым само по себе, поэтому пустоту проверяет ветка.
    if from.text.is_empty() && from.attachment_ids.is_empty() {
        return Err(CreateError::Invalid("content"));
    }
    // Коммит лежит в репозитории исходной сессии на её машине, и только там.
    if req.machine_id != derived.machine_id {
        return Err(CreateError::Invalid("machine_id"));
    }
    if req.workdir != derived.workdir {
        return Err(CreateError::Invalid("workdir"));
    }
    if req.resume_native_id.is_some() {
        return Err(CreateError::Invalid("resume_native_id"));
    }
    // Без сеанса о способностях машины судить нельзя: это недоступность, а не отсутствие.
    if registry.session_info(req.machine_id).is_none() {
        return Err(CreateError::MachineUnavailable);
    }
    // Каталог вне git: ветка работает в нём же, рабочая копия не нужна.
    if derived.base.source != BranchBaseSource::NoGit {
        req.worktree_source = Some(WorktreeSource {
            base: derived.revision.clone(),
        });
    }
    let title = req.title.clone();
    // Решение фиксируется при создании и перепроверяется перед отправкой старта. Возможности
    // берутся у машины: соединение, которое будет исполнять старт, может оказаться старее.
    let decision = decide(
        &mut *conn,
        from.conversation_id,
        from.input_id,
        &req.harness,
        &req.model,
        req.machine_id,
        &registry.capabilities(req.machine_id),
    )
    .await?;
    let created = conversations::create_in_tx(
        conn,
        req,
        limits,
        correlation_id,
        registry,
        decision.recipe.as_ref(),
        false,
    )
    .await?;
    let id = created.conversation_id;

    // Всегда два блока, даже с пустым вторым: по ним предисловие отличается от сообщения.
    // Нативная ветка доставит только второй блок и вложения, текстовая — оба.
    let preface = preface(&derived.title, &derived.excerpt);
    let content = vec![
        ContentBlock::Text {
            text: preface.clone(),
        },
        ContentBlock::Text {
            text: from.text.clone(),
        },
    ];
    let submitted = submit_owner_forwarded_input_in_tx(
        conn,
        &SubmitInput {
            owner_id,
            conversation_id: id,
            idempotency_key: format!("branch-{}", id.simple()),
            content,
            received_at: chrono::Utc::now(),
            correlation_id,
            origin: None,
        },
        &from.attachment_ids,
        from.conversation_id,
    )
    .await?;
    // Приём ввода назвал бы сессию по предисловию: название — по словам владельца.
    if title.as_deref().is_none_or(|title| title.trim().is_empty()) {
        let words = if from.text.trim().is_empty() {
            derived.title.clone()
        } else {
            from.text.clone()
        };
        let words = [ContentBlock::Text { text: words }];
        if conversations::auto_title_in_tx(conn, owner_id, id, &words).await? {
            conversations::emit_attributes(conn, owner_id, id, correlation_id).await?;
        }
    }
    record(
        conn,
        id,
        &derived,
        &from,
        submitted.input_id,
        &preface,
        &decision,
        correlation_id,
    )
    .await?;
    Ok(created)
}

#[allow(clippy::too_many_arguments)]
async fn record(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    derived: &Derived,
    from: &BranchFrom,
    input_id: Uuid,
    preface: &str,
    decision: &BranchDecision,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let id = Uuid::now_v7();
    let recipe = decision.recipe.as_ref();
    let reason = decision.reason.map(BranchStartReason::as_str).unwrap_or("");
    // Событие встаёт раньше места первого ввода в ленте: то назначается квитанцией.
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: conversation_id,
            },
            kind: "session_branched",
            conversation_id: Some(conversation_id),
            execution_id: None,
            payload: json!({
                "id": id,
                "source_conversation_id": from.conversation_id,
                "source_input_id": from.input_id,
                "source_title": derived.title,
                "input_id": input_id,
                "base_commit": derived.base.commit,
                "base_source": derived.base.source,
            }),
            correlation_id,
        },
    )
    .await?;
    sqlx::query(
        "insert into conversation_branches
           (conversation_id,id,source_conversation_id,source_input_id,source_title,input_id,
            base_commit,base_source,excerpt,start_path,start_reason,preface,
            fork_harness,fork_native_session_id,fork_cut,created_seq,created_at)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
    )
    .bind(conversation_id)
    .bind(id)
    .bind(from.conversation_id)
    .bind(from.input_id)
    .bind(&derived.title)
    .bind(input_id)
    .bind(&derived.base.commit)
    .bind(derived.base.source.as_str())
    .bind(&derived.excerpt)
    .bind(decision.path.as_str())
    .bind(reason)
    .bind(preface)
    .bind(recipe.map(|recipe| recipe.harness.as_str()))
    .bind(recipe.map(|recipe| recipe.native_session_id.as_str()))
    .bind(recipe.map(|recipe| recipe.cut.as_str()))
    .bind(event.scope_seq)
    .bind(event.committed_at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Строки ветвления страницы ленты одним запросом.
pub(crate) async fn views(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, BranchView>, sqlx::Error> {
    sqlx::query(
        "select *, canterlot_rewound_item(conversation_id, created_seq, null) rewound_by
           from conversation_branches where id = any($1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| {
        let id: Uuid = row.try_get("id")?;
        Ok((
            id,
            BranchView {
                id,
                source_conversation_id: row.try_get("source_conversation_id")?,
                source_input_id: row.try_get("source_input_id")?,
                source_title: row.try_get("source_title")?,
                input_id: row.try_get("input_id")?,
                base_commit: row.try_get("base_commit")?,
                base_source: BranchBaseSource::parse(row.try_get("base_source")?),
                created_seq: row.try_get::<i64, _>("created_seq")?.to_string(),
                created_at: conversations::time(row.try_get("created_at")?),
                rewound_by: row.try_get("rewound_by")?,
            },
        ))
    })
    .collect()
}

/// Исходная сессия удаляется окончательно: ветки остаются, ссылка и название — нет. Ветку,
/// чей старт доказуемо ещё не уходил с хаба, удалённый источник оставляет без родной сессии:
/// её старт повторяется текстом, как при окончательном отказе форка. Захваченный или
/// переданный старт сохраняет выбранный путь: его разбирает сверка и защита при сборке
/// команды, а отказ форка — обычный текстовый запасной путь.
pub(crate) async fn forget_source_in_tx(
    conn: &mut PgConnection,
    source: Uuid,
) -> Result<(), sqlx::Error> {
    // Очередь ребёнка — тот же замок, что у захвата его старта: между проверкой «старт не
    // уходил» и стиранием рецепта воркер не получит этот старт.
    let children: Vec<Uuid> = sqlx::query_scalar(
        "select conversation_id from conversation_branches
          where source_conversation_id=$1 and start_path='native'
          order by conversation_id",
    )
    .bind(source)
    .fetch_all(&mut *conn)
    .await?;
    if !children.is_empty() {
        sqlx::query(
            "select conversation_id from queue_state
              where conversation_id=any($1) order by conversation_id for update",
        )
        .bind(&children)
        .fetch_all(&mut *conn)
        .await?;
    }
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "select b.conversation_id from conversation_branches b
          where b.source_conversation_id=$1 and b.start_path='native'
            and not exists(select 1 from inputs i
                             join commands c on c.id=i.command_id
                             join executions e on e.id=c.execution_id
                            where e.conversation_id=b.conversation_id
                              and i.state in ('transmitting','accepted','acceptance_unconfirmed'))
            and not exists(select 1 from commands c
                            where c.conversation_id=b.conversation_id
                              and c.kind='start_execution'
                              and (c.dispatch_claimed_at is not null
                                   or c.delivery_state <> 'pending'))
          order by b.conversation_id",
    )
    .bind(source)
    .fetch_all(&mut *conn)
    .await?;
    let branches: Vec<Uuid> = sqlx::query_scalar(
        "update conversation_branches
            set source_conversation_id=null, source_input_id=null, source_title=''
          where source_conversation_id=$1 returning conversation_id",
    )
    .bind(source)
    .fetch_all(&mut *conn)
    .await?;
    if !pending.is_empty() {
        sqlx::query(
            "update conversation_branches
                set start_path='text', start_reason=$2, fork_harness=null,
                    fork_native_session_id=null, fork_cut=null
              where conversation_id = any($1)",
        )
        .bind(&pending)
        .bind(BranchStartReason::ForkFailed.as_str())
        .execute(&mut *conn)
        .await?;
        sqlx::query("update executions set fork_recipe=null where conversation_id = any($1)")
            .bind(&pending)
            .execute(&mut *conn)
            .await?;
        sqlx::query(
            "update commands set payload = payload - 'fork_recipe'
              where kind='start_execution' and conversation_id = any($1)
                and payload ? 'fork_recipe'",
        )
        .bind(&pending)
        .execute(&mut *conn)
        .await?;
    }
    for branch in branches {
        sqlx::query(
            "update events set payload=payload||
               '{\"source_conversation_id\":null,\"source_input_id\":null,\"source_title\":\"\"}'::jsonb
             where scope=$1 and kind='session_branched'",
        )
        .bind(format!("conversation:{branch}"))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_negotiated_fork_capabilities_are_the_worker_names() {
        for (harness, known) in [
            (
                "claude_code",
                crate::session::CAPABILITY_FORK_AT_V1_CLAUDE_CODE,
            ),
            ("codex", crate::session::CAPABILITY_FORK_AT_V1_CODEX),
        ] {
            assert_eq!(crate::session::fork_at_capability(harness), known);
        }
    }

    #[test]
    fn a_cut_inside_a_code_block_reopens_it() {
        let full = format!("```\n{}```\n\nконец", "строка кода\n".repeat(8_000));
        let (excerpt, truncated) = capped(full);
        assert!(truncated);
        assert!(excerpt.len() <= EXCERPT_BYTES);
        assert_eq!(fence_lines(&excerpt) % 2, 0);
        assert!(excerpt.ends_with("конец"));
    }

    #[test]
    fn an_inherited_cut_is_still_reported() {
        let (cut, _) = capped("строка истории\n".repeat(8_000));
        let (again, truncated) = capped(cut.clone());
        assert_eq!(again, cut);
        assert!(truncated);
        assert!(!capped("короткая история".into()).1);
    }

    #[test]
    fn a_tool_summary_is_one_short_line() {
        assert_eq!(one_line("a\n  b\tc"), "a b c");
        let long = one_line(&"ж".repeat(500));
        assert_eq!(long.chars().count(), TOOL_SUMMARY_CHARS + 1);
        assert!(long.ends_with('…'));
    }
}
