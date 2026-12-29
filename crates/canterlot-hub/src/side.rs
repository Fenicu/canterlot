//! Боковой чат: read-only копия сессии, форкнутая от её нативной записи.
//!
//! Копия не видна в списках, не шлёт пушей и не трогает очередь родителя. Строка
//! `conversations.side_of` — единственная связь; удаление идёт приложением, без каскада.
//!
//! Порядок блокировок общий для хаба (docs/design/README.md, «Боковые копии и удаление»):
//! замок владельца, курсоры журналов, строка провайдера, очереди, строки разговоров. Копии
//! заводят и убирают только под замком владельца, а их очереди берутся раньше строк.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    delivery::LockedQueue,
    executions,
    model::{HoldReason, PauseReason},
    session::{CAPABILITY_SIDE_CHAT_V1, Registry},
};

/// Инструкция, которая уходит агенту на каждом старте копии.
pub const SIDE_INSTRUCTION: &str = "You are a read-only side assistant forked from the session described below. Answer the owner's questions about it. Do not modify files, do not run commands that change state, do not start other work.";

/// Инструкция копии уходит режимом пресета: режимы `clean` и `owner` не принимают текст.
const SIDE_PRESET_ID: &str = "00000000-0000-4000-8000-00000000a1de";

const PREFACE_LIMIT: usize = 2000;
const PREFACE_ENTRY_LIMIT: usize = 600;

/// Харнессы, чей форк читает живой файл родителя. OpenCode открывает второй сервер
/// на общей базе, Pi читает файл сессии, пока родитель может в него писать:
/// копия стартует только на простое. Один список на проверку и на уборку очереди.
const LIVE_FORK_HARNESSES: &[&str] = &["opencode", "pi"];

fn live_fork_harness(harness: &str) -> bool {
    LIVE_FORK_HARNESSES.contains(&harness)
}

fn live_fork_harness_sql() -> String {
    LIVE_FORK_HARNESSES
        .iter()
        .map(|harness| format!("'{harness}'"))
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Debug, Error)]
pub enum SideError {
    #[error("conversation not found")]
    NotFound,
    #[error("side chat unsupported for this harness")]
    UnsupportedHarness,
    #[error("worker capability missing")]
    CapabilityMissing,
    /// Копия всегда `read_only`, а песочница Codex на машине не работает.
    #[error("codex sandbox unavailable")]
    CodexSandboxUnavailable,
    #[error("conversation is already a side chat")]
    ParentIsSide,
    #[error("parent has no native session yet")]
    NoNativeId,
    #[error("parent session is busy")]
    ParentBusy,
    #[error("side execution is live")]
    Live,
    /// Замок вне порядка не достался: удаление повторяют целиком.
    #[error("side chat is busy")]
    Busy,
    /// Родитель — защищённая копия: обычная боковая копия от него запрещена.
    #[error("guarded copy is protected")]
    GuardedCopy,
    /// Родитель — именованный чат Go: нативную историю профиля не копируем.
    #[error("named go conversation cannot be copied")]
    NamedProfile,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

/// Строка ответа на создание: `created=false` значит, что копия уже была.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct SideView {
    pub conversation_id: Uuid,
    pub created: bool,
}

/// Родитель занят ходом. OpenCode форкают только на простое: второй сервер на общей
/// базе при активном ходе не проверен и может запустить восстановление чужого хода.
/// Pi читает файл родителя через `--fork`, пока родитель может в него писать.
pub async fn parent_busy(conn: &mut PgConnection, parent_id: Uuid) -> Result<bool, sqlx::Error> {
    let row: Option<(String, String)> = sqlx::query_as(
        "select c.harness, coalesce(d.activity_state,'idle')
           from conversations c
           left join conversation_derived d on d.conversation_id=c.id
          where c.id=$1",
    )
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.is_some_and(|(harness, state)| live_fork_harness(&harness) && state != "idle"))
}

/// Копия разговора `parent_id` не запустится: она `read_only`, а у Codex на его машине нет песочницы.
pub(crate) async fn codex_sandbox_missing(
    conn: &mut PgConnection,
    parent_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "select c.harness, h.sandbox_unavailable
           from conversations c
           left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
          where c.id=$1",
    )
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.is_some_and(|(harness, reason)| {
        crate::conversations::needs_missing_sandbox(
            &harness,
            "read_only",
            reason.as_deref().unwrap_or_default(),
        )
    }))
}

fn assemble_instruction(text: String) -> String {
    if text.trim().is_empty() {
        SIDE_INSTRUCTION.to_owned()
    } else {
        format!("{text}\n\n{SIDE_INSTRUCTION}")
    }
}

/// Общая часть старта копии: поля полезной нагрузки, граница форка и инструкция.
/// Вызывается из `executions` в той же транзакции, что и вставка исполнения.
///
/// Пресет ставится на каждом старте: ни один харнесс не хранит его в самой беседе.
/// Claude Code получает `--append-system-prompt-file` при каждом запуске, OpenCode и Pi
/// собирают каталог исполнения заново, а Codex форкает эфемерную ветку без инструкций.
pub(crate) async fn prepare_start_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    parent_id: Uuid,
    parent_native: String,
    instructions: &mut Value,
    payload: &mut Value,
) -> Result<(), sqlx::Error> {
    payload["isolate_mcp"] = json!(true);
    payload["canterlot_mcp"] = json!("side");
    payload["fork_from_native"] = json!(parent_native);
    let text = instructions
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    instructions["mode"] = json!("preset");
    instructions["preset_id"] = json!(SIDE_PRESET_ID);
    instructions["revision"] = json!(1);
    instructions["title"] = json!("Боковой чат");
    instructions["text"] = json!(assemble_instruction(text));
    // Граница — место родителя в его журнале и в нумерации ленты. Всё, что появится
    // после неё, попадёт в сводку; блоки, ещё стримящиеся сейчас, тоже считаются после.
    let journal: Option<i64> = sqlx::query_scalar(
        "select committed_seq from journal_cursors j
          join executions e on e.id=j.execution_id
         where e.conversation_id=$1 order by j.committed_seq desc limit 1",
    )
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let seq: Option<i64> = sqlx::query_scalar(
        "select greatest(
           coalesce((select max(feed_seq) from inputs where conversation_id=$1),0),
           coalesce((select max(created_seq) from blocks where conversation_id=$1),0))",
    )
    .bind(parent_id)
    .fetch_one(&mut *conn)
    .await?;
    let boundary = json!({"journal_seq": journal, "seq": seq.unwrap_or(0)});
    sqlx::query("update conversations set side_boundary=$2 where id=$1")
        .bind(conversation_id)
        .bind(boundary)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn create(
    pool: &PgPool,
    owner_id: Uuid,
    parent_id: Uuid,
    correlation_id: Uuid,
    registry: &Registry,
) -> Result<SideView, SideError> {
    let capability = sqlx::query_scalar::<_, Uuid>(
        "select machine_id from conversations where id=$1 and owner_id=$2",
    )
    .bind(parent_id)
    .bind(owner_id)
    .fetch_optional(pool)
    .await?
    .is_some_and(|machine| registry.has_capability(machine, CAPABILITY_SIDE_CHAT_V1));
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            // Замок владельца — общий для создания, удаления и пересоздания копии: под ним
            // удаление знает все копии раньше, чем берёт их очереди.
            crate::conversations::lock_owner(&mut *conn, owner_id).await?;
            // Строка родителя не даёт ему уйти в корзину. Ключ она не меняет, поэтому
            // ссылкам на родителя, которые пишет старт его копии, не мешает.
            let parent = sqlx::query(
                "select machine_id,harness,workdir,model,effort,title,side_of
                   from conversations
                  where id=$1 and owner_id=$2 and trashed_at is null
                  for no key update",
            )
            .bind(parent_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(SideError::NotFound)?;
            if parent.try_get::<Option<Uuid>, _>("side_of")?.is_some() {
                return Err(SideError::ParentIsSide);
            }
            if crate::guarded_copy::is_guarded_in_tx(&mut *conn, parent_id).await? {
                return Err(SideError::GuardedCopy);
            }
            if crate::go_named::is_named_conversation_in_tx(&mut *conn, parent_id).await? {
                return Err(SideError::NamedProfile);
            }
            if !capability {
                return Err(SideError::CapabilityMissing);
            }
            if let Some(existing) = sqlx::query_scalar::<_, Uuid>(
                "select id from conversations
                  where side_of=$1 and side_kind='chat' and trashed_at is null",
            )
            .bind(parent_id)
            .fetch_optional(&mut *conn)
            .await?
            {
                return Ok(SideView {
                    conversation_id: existing,
                    created: false,
                });
            }
            // Уже заведённая копия выше возвращается: история в ней остаётся доступной.
            if codex_sandbox_missing(&mut *conn, parent_id).await? {
                return Err(SideError::CodexSandboxUnavailable);
            }
            // Пока откат родителя не засеян, форкать нечего, но копию завести можно: она
            // стартует, когда свежая сессия получит историю.
            let source = executions::fork_source(&mut *conn, parent_id).await?;
            if source.native.is_none() && !source.rewinding {
                return Err(SideError::NoNativeId);
            }
            if parent_busy(&mut *conn, parent_id).await? {
                return Err(SideError::ParentBusy);
            }
            let id = insert_copy_in_tx(&mut *conn, owner_id, parent_id, &parent, "chat").await?;
            let _ = correlation_id;
            Ok(SideView {
                conversation_id: id,
                created: true,
            })
        })
    })
    .await
}

/// Строка скрытой копии родителя: read-only, без очереди и родителя в дереве делегатов.
/// Родитель уже заблокирован вызывающим. Вид копии (`chat` или `report`) ложится в метку.
pub(crate) async fn insert_copy_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    parent_id: Uuid,
    parent: &sqlx::postgres::PgRow,
    kind: &str,
) -> Result<Uuid, sqlx::Error> {
    if crate::go_named::is_named_conversation_in_tx(&mut *conn, parent_id).await? {
        return Err(sqlx::Error::Protocol(
            "named_go_conversation_copy_unsupported".into(),
        ));
    }
    let harness: String = parent.try_get("harness")?;
    let machine_id: Uuid = parent.try_get("machine_id")?;
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into conversations
           (id,owner_id,machine_id,harness,workdir,title,title_source,model,effort,
            permission_mode,instruction_profile,instruction_preset_revision,
            crunch_enabled,parent_conversation_id,spawn_depth,side_of,side_kind,
            memory_domain,memory_project)
         select $1,$2,$3,$4,$5,$6,'auto',$7,$8,'read_only','clean',null,
                false,null,0,$9,$10,p.memory_domain,p.memory_project
           from conversations p where p.id=$9",
    )
    .bind(id)
    .bind(owner_id)
    .bind(machine_id)
    .bind(&harness)
    .bind(parent.try_get::<String, _>("workdir")?)
    .bind(parent.try_get::<String, _>("title")?)
    .bind(parent.try_get::<String, _>("model")?)
    .bind(parent.try_get::<String, _>("effort")?)
    .bind(parent_id)
    .bind(kind)
    .execute(&mut *conn)
    .await?;
    sqlx::query("insert into queue_state(conversation_id,hold_reasons) values($1,$2)")
        .bind(id)
        .bind(sqlx::types::Json(vec![HoldReason::NoLiveExecution]))
        .execute(&mut *conn)
        .await?;
    sqlx::query("insert into conversation_derived(conversation_id,effective_model,effective_effort,effective_permission_mode,crunch_enabled,hold_reasons,activity_evidence) select id,model,effort,permission_mode,crunch_enabled,q.hold_reasons,'{\"kind\":\"idle\",\"last_turn_at\":null,\"background_work\":null}' from conversations c join queue_state q on q.conversation_id=c.id where c.id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(id)
}

/// Курсоры журналов разговоров `$1` и всех их копий у владельца `$2`.
macro_rules! family_journals {
    () => {
        "from journal_cursors j
           join executions e on e.id=j.execution_id
           join conversations c on c.id=e.conversation_id
          where (c.id=any($1) or c.side_of=any($1)) and c.owner_id=$2"
    };
}

/// Курсоры журналов и очереди разговоров `ids` и всех их копий; возвращает разговоры, чьи
/// очереди взяты. Берутся раньше любой их строки: старт копии держит её очередь и потом пишет
/// в её строку, а приём пачки копии держит курсор и ждёт строку провайдера, за которой разбор
/// лимитов ждёт очередь родителя. Вызывающий держит замок владельца.
///
/// Первая пачка нового исполнения могла фиксироваться, пока ждали очереди: её курсора первый
/// просмотр не видел, а следующая пачка держит его и ждёт очередь. Поэтому под очередями
/// курсоры берутся только без ожидания, и `None` значит, что всю транзакцию надо откатить и
/// повторить. Пока очереди взяты, новый курсор исполнения не появится: его привязка берёт
/// очередь раньше. Поэтому повторный вызов для той же семьи внутри транзакции ничего не ждёт.
pub(crate) async fn lock_family_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    ids: &[Uuid],
) -> Result<Option<Vec<Uuid>>, sqlx::Error> {
    sqlx::query(concat!(
        "select j.journal_id ",
        family_journals!(),
        " order by j.journal_id for update of j"
    ))
    .bind(ids)
    .bind(owner_id)
    .execute(&mut *conn)
    .await?;
    let queues: Vec<Uuid> = sqlx::query_scalar(
        "select q.conversation_id from queue_state q
           join conversations c on c.id=q.conversation_id
          where (c.id=any($1) or c.side_of=any($1)) and c.owner_id=$2
          order by q.conversation_id for update of q",
    )
    .bind(ids)
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let complete: bool = sqlx::query_scalar(concat!(
        "with held as materialized (select j.journal_id ",
        family_journals!(),
        " for update of j skip locked) select (select count(*) from held) = (select count(*) ",
        family_journals!(),
        ")"
    ))
    .bind(ids)
    .bind(owner_id)
    .fetch_one(conn)
    .await?;
    Ok(complete.then_some(queues))
}

/// Удаление копии: сначала остановка, затем обычный путь удаления. Ответ `false` —
/// исполнение ещё живо, его остановку заказали, строки уберёт следующий проход.
pub(crate) async fn stop_and_delete_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    correlation_id: Uuid,
) -> Result<bool, crate::deletion::DeleteError> {
    if executions::live(&mut *conn, id).await?.is_some() {
        let _ =
            crate::delivery::control::stop_in_tx(&mut *conn, owner_id, id, false, correlation_id)
                .await;
        return Ok(false);
    }
    crate::deletion::delete_side_in_tx(&mut *conn, owner_id, id, correlation_id).await?;
    Ok(true)
}

/// Остановка и удаление всех копий родителя: чата владельца и копий отчётов.
/// Возвращает `false`, если какая-то копия ещё остановится. Вызывающий уже взял
/// [`lock_family_in_tx`]: здесь берутся строки копий.
pub(crate) async fn stop_and_delete_for_parent_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    parent_id: Uuid,
    correlation_id: Uuid,
) -> Result<bool, crate::deletion::DeleteError> {
    let sides: Vec<Uuid> =
        sqlx::query_scalar("select id from conversations where side_of=$1 order by id for update")
            .bind(parent_id)
            .fetch_all(&mut *conn)
            .await?;
    let mut all_gone = true;
    for side in sides {
        all_gone &= stop_and_delete_in_tx(&mut *conn, owner_id, side, correlation_id).await?;
    }
    Ok(all_gone)
}

pub async fn remove(
    pool: &PgPool,
    owner_id: Uuid,
    parent_id: Uuid,
    correlation_id: Uuid,
) -> Result<bool, SideError> {
    const ATTEMPTS: u32 = 3;
    let mut attempt = 1;
    loop {
        match remove_once(pool, owner_id, parent_id, correlation_id).await {
            Err(SideError::Busy) if attempt < ATTEMPTS => {
                tokio::time::sleep(crate::db::retry_delay(Uuid::now_v7(), attempt)).await;
                attempt += 1;
            }
            removed => return removed,
        }
    }
}

async fn remove_once(
    pool: &PgPool,
    owner_id: Uuid,
    parent_id: Uuid,
    correlation_id: Uuid,
) -> Result<bool, SideError> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            // Строку родителя удаление копии не берёт: с созданием копии его разводит
            // замок владельца.
            crate::conversations::lock_owner(&mut *conn, owner_id).await?;
            let found: bool = sqlx::query_scalar(
                "select exists(select 1 from conversations where id=$1 and owner_id=$2)",
            )
            .bind(parent_id)
            .bind(owner_id)
            .fetch_one(&mut *conn)
            .await?;
            if !found {
                return Err(SideError::NotFound);
            }
            let side: Option<Uuid> = sqlx::query_scalar(
                "select id from conversations where side_of=$1 and side_kind='chat'",
            )
            .bind(parent_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some(side) = side else { return Ok(false) };
            lock_family_in_tx(&mut *conn, owner_id, &[side])
                .await?
                .ok_or(SideError::Busy)?;
            stop_and_delete_in_tx(&mut *conn, owner_id, side, correlation_id)
                .await
                .map_err(|error| match error {
                    crate::deletion::DeleteError::Live => SideError::Live,
                    crate::deletion::DeleteError::NotFound => SideError::NotFound,
                    crate::deletion::DeleteError::Db(error) => SideError::Db(error),
                    crate::deletion::DeleteError::Busy => SideError::Busy,
                    _ => SideError::Live,
                })
        })
    })
    .await
}

/// Ввод в боковой чат сам поднимает исполнение: следующая копия форкается заново.
/// OpenCode ждёт простоя родителя и держит ввод с понятной причиной.
pub(crate) async fn start_for_input_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), SideError> {
    let side: Option<Uuid> = sqlx::query_scalar("select side_of from conversations where id=$1")
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
    let Some(parent_id) = side else {
        return Ok(());
    };
    if executions::live(&mut *conn, conversation_id)
        .await?
        .is_some()
    {
        return Ok(());
    }
    if parent_busy(&mut *conn, parent_id).await?
        || crate::rewinds::unresolved(&mut *conn, parent_id).await?
    {
        hold_for_parent_in_tx(&mut *conn, conversation_id, correlation_id).await?;
        return Ok(());
    }
    clear_hold(&mut *conn, conversation_id).await?;
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    queue
        .pause_reasons
        .0
        .retain(|reason| *reason != PauseReason::UserStop);
    let slot = queue.slot()?;
    queue.save(&mut *conn, &slot, None, correlation_id).await?;
    match executions::start_held_in_tx(&mut *conn, owner_id, conversation_id, correlation_id).await
    {
        Ok(_) => Ok(()),
        Err(executions::ExecutionError::AlreadyLive { .. }) => Ok(()),
        Err(executions::ExecutionError::Db(error)) => Err(SideError::Db(error)),
        // У копии нет «Возобновить»: молча принятый вопрос так и остался бы в очереди.
        Err(executions::ExecutionError::CodexSandboxUnavailable) => {
            Err(SideError::CodexSandboxUnavailable)
        }
        // Откат родителя зафиксировался между проверкой и стартом, форкать пока нечего или
        // сменившаяся строка пары занята: копию поднимет обход.
        Err(
            executions::ExecutionError::ParentRewinding | executions::ExecutionError::ProviderBusy,
        ) => {
            hold_for_parent_in_tx(conn, conversation_id, correlation_id).await?;
            Ok(())
        }
        Err(_) => Ok(()),
    }
}

/// Копия ждёт родителя; отпускает обход [`sweep`].
pub(crate) async fn hold_for_parent_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if !queue.hold_reasons.0.contains(&HoldReason::SideParentBusy) {
        queue.hold_reasons.0.push(HoldReason::SideParentBusy);
        let slot = queue.slot()?;
        queue.save(conn, &slot, None, correlation_id).await?;
    }
    Ok(())
}

pub(crate) async fn clear_hold(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update queue_state set hold_reasons=(
           select coalesce(jsonb_agg(value),'[]'::jsonb)
           from jsonb_array_elements(hold_reasons) value
           where value->>'reason' <> 'side_parent_busy')
         where conversation_id=$1",
    )
    .bind(conversation_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Сводка о сессии для агента. Составляется один раз на выдачу ввода и хранится в
/// полезной нагрузке команды, поэтому повтор отправки не меняет текст.
pub async fn compose_preface(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    // Материал родителя защищённой копии не сочиняется никогда, даже если вызов
    // обошёл выдачу: префикс такой копии несёт только будущая выдача.
    if crate::guarded_copy::is_guarded_in_tx(conn, conversation_id).await? {
        return Err(sqlx::Error::Protocol(
            "guarded copy has no side preface".into(),
        ));
    }
    let row = sqlx::query(
        "select c.side_of, c.side_boundary, p.title,
                coalesce(d.activity_state,'idle') state, d.activity_evidence evidence
           from conversations c
           join conversations p on p.id=c.side_of
           left join conversation_derived d on d.conversation_id=p.id
          where c.id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let parent_id: Uuid = row.try_get("side_of")?;
    let boundary: Value = row
        .try_get::<Option<Value>, _>("side_boundary")?
        .unwrap_or_else(|| json!({"seq": 0}));
    let after: i64 = boundary["seq"].as_i64().unwrap_or(0);
    let title: String = row.try_get("title")?;
    let state: String = row.try_get("state")?;
    let evidence: Value = row
        .try_get::<Option<Value>, _>("evidence")?
        .unwrap_or_else(|| json!({}));
    // Список задач, записанный до отката, свежей сессии и её копии не принадлежит.
    let todos: Option<Value> = sqlx::query_scalar(
        "select items from agent_todos t where conversation_id=$1 and lane_block_id is null
           and not exists(select 1 from conversation_rewinds w
                           where w.conversation_id=t.conversation_id and w.state<>'undone'
                             and w.fence_generation>=t.generation)",
    )
    .bind(parent_id)
    .fetch_optional(&mut *conn)
    .await?;
    let owner_rows: Vec<(i64, Value)> = sqlx::query_as(
        "select feed_seq, content from inputs
          where conversation_id=$1 and feed_seq>$2
            and state not in ('cancelled','rejected')
            and canterlot_rewound_input(conversation_id, feed_seq) is null
          order by feed_seq",
    )
    .bind(parent_id)
    .bind(after)
    .fetch_all(&mut *conn)
    .await?;
    let agent_rows: Vec<(i64, String)> = sqlx::query_as(
        "select created_seq, content from blocks
          where conversation_id=$1 and kind='text' and parent_block_id is null
            and created_seq>$2 and btrim(content)<>''
            and canterlot_rewound_block(block_id) is null
          order by created_seq",
    )
    .bind(parent_id)
    .bind(after)
    .fetch_all(&mut *conn)
    .await?;
    let mut entries: Vec<(i64, char, String)> = Vec::new();
    for (seq, content) in owner_rows {
        let text = input_text(&content);
        if !text.trim().is_empty() {
            entries.push((seq, 'В', clip_entry(&text)));
        }
    }
    for (seq, text) in agent_rows {
        entries.push((seq, 'А', clip_agent(&text)));
    }
    entries.sort_by_key(|(seq, _, _)| *seq);
    let mut tail = String::new();
    for (_, who, text) in entries.into_iter().rev() {
        let line = format!("{who}: {text}\n");
        if !tail.is_empty() && tail.len() + line.len() + 400 > PREFACE_LIMIT {
            break;
        }
        tail.insert_str(0, &line);
    }
    let mut preface = format!(
        "Сессия: {title}\nСостояние: {state} ({})\n",
        compact(&evidence)
    );
    if let Some(items) = todos.filter(|items| items.as_array().is_some_and(|a| !a.is_empty())) {
        preface.push_str(&format!("Задачи: {}\n", compact(&items)));
    }
    if !tail.is_empty() {
        preface.push_str("После границы, свежее в конце:\n");
        preface.push_str(&tail);
    }
    if preface.len() > PREFACE_LIMIT {
        let mut cut = PREFACE_LIMIT;
        while !preface.is_char_boundary(cut) {
            cut -= 1;
        }
        preface.truncate(cut);
    }
    Ok(Some(preface))
}

fn input_text(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn clip_entry(text: &str) -> String {
    let text = text.trim();
    if text.len() <= PREFACE_ENTRY_LIMIT {
        return text.to_owned();
    }
    let mut cut = PREFACE_ENTRY_LIMIT;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// Длинный ответ агента сокращается до первой и последней строки: середина в сводке
/// всё равно не поместится, а конец обычно и есть итог.
fn clip_agent(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() > 2 || text.len() > 240 {
        let first = lines.first().copied().unwrap_or_default();
        let last = lines.last().copied().unwrap_or_default();
        clip_entry(&format!("{first} … {last}"))
    } else {
        clip_entry(text)
    }
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.len() <= 300 {
        return text;
    }
    let mut cut = 300;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// Уборка боковых чатов: отпускает удержанные вводы после простоя родителя, гасит
/// копию без хода и убирает строки, чей родитель уже удалён.
pub async fn sweep(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    // Сбой одной фазы не отменяет остальные: тик доходит до отчётов и заданий.
    let phases = [
        ("release_waiting", release_waiting(pool).await),
        ("stop_idle", stop_idle(pool, now).await),
        ("purge_orphans", purge_orphans(pool).await),
    ];
    let mut first_error = None;
    for (phase, result) in phases {
        if let Err(error) = result {
            tracing::warn!(kind = "side_sweep_failed", phase, error = %crate::dberr::describe(&error), "side chat sweep phase failed");
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

async fn release_waiting(pool: &PgPool) -> Result<(), sqlx::Error> {
    // Список харнессов один на проверку `parent_busy` и на эту уборку.
    let sql = format!(
        "select c.id, c.owner_id, c.side_of
           from conversations c
           join conversations p on p.id=c.side_of
           join queue_state q on q.conversation_id=c.id
           left join conversation_derived d on d.conversation_id=p.id
          where q.hold_reasons @> '[{{\"reason\":\"side_parent_busy\"}}]'::jsonb
            and exists(select 1 from inputs i where i.conversation_id=c.id and i.state='queued')
            and not exists(select 1 from conversation_rewinds r
                            where r.conversation_id=p.id and r.state in ('pending','dispatched'))
            and (p.harness not in ({}) or coalesce(d.activity_state,'idle')='idle')",
        live_fork_harness_sql()
    );
    let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?;
    let had_rows = !rows.is_empty();
    for (id, owner_id, _parent) in rows {
        if let Err(error) = release_one(pool, id, owner_id).await {
            tracing::warn!(kind = "side_release_failed", conversation_id = %id, error = %crate::dberr::describe(&error), "side input release failed");
        }
    }
    if had_rows {
        crate::scheduler::notify_pool(pool);
    }
    Ok(())
}

async fn release_one(pool: &PgPool, id: Uuid, owner_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    // Строка провайдера раньше очереди: снятие удержания уже берёт очередь копии.
    executions::share_provider_in_tx(&mut tx, owner_id, id).await?;
    clear_hold(&mut tx, id).await?;
    match executions::start_held_in_tx(&mut tx, owner_id, id, Uuid::now_v7()).await {
        // Родитель не готов (откат или нет записи для форка) или сменившаяся строка пары
        // занята: удержание остаётся.
        Err(
            executions::ExecutionError::ParentRewinding | executions::ExecutionError::ProviderBusy,
        ) => tx.rollback().await,
        Err(executions::ExecutionError::Db(error)) => {
            let _ = tx.rollback().await;
            Err(error)
        }
        // Копию запустить нечем, а владелец отказ не увидит: у ввода копии отчёта остаётся
        // причина, по ней карточка рутины падает сразу, а не через два часа ожидания.
        Err(executions::ExecutionError::CodexSandboxUnavailable) => {
            sqlx::query(
                "update inputs set reject_reason=$2
                  where conversation_id=$1 and state='queued'
                    and exists(select 1 from conversations
                                where id=$1 and side_kind='report')",
            )
            .bind(id)
            .bind(executions::SANDBOX_OUTCOME)
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        }
        _ => tx.commit().await,
    }
}

async fn stop_idle(pool: &PgPool, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    #[cfg(test)]
    crate::scheduler::sweep_faults::check(false)?;
    let cutoff = now - chrono::TimeDelta::minutes(30);
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select c.id, c.owner_id
           from conversations c
           join queue_state q on q.conversation_id=c.id
           left join conversation_derived d on d.conversation_id=c.id
          where c.side_of is not null and c.trashed_at is null
            and exists(select 1 from executions e
                        where e.conversation_id=c.id
                          and e.state in ('created','starting','running','stopping'))
            and q.run_slot='free' and coalesce(d.queue_queued,0)=0
            and coalesce(d.activity_state,'idle')='idle'
            and not exists(select 1 from requests r
                            where r.conversation_id=c.id and r.state='open')
            and coalesce(d.last_activity_at,
                         (select max(e.created_at) from executions e
                           where e.conversation_id=c.id),
                         '-infinity'::timestamptz) < $1",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    for (id, owner_id) in rows {
        let mut conn = pool.acquire().await?;
        if let Err(error) =
            crate::delivery::control::stop_in_tx(&mut conn, owner_id, id, false, Uuid::now_v7())
                .await
        {
            tracing::warn!(kind = "side_idle_stop_failed", conversation_id = %id, error = %error, "side idle stop failed");
        }
    }
    Ok(())
}

async fn purge_orphans(pool: &PgPool) -> Result<(), sqlx::Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select c.id, c.owner_id from conversations c
          where c.side_of is not null
            and (c.trashed_at is not null
                 or exists(select 1 from conversations p
                            where p.id=c.side_of and p.trashed_at is not null)
                 or not exists(select 1 from conversations p where p.id=c.side_of))
            and not exists(select 1 from executions e
                            where e.conversation_id=c.id
                              and e.state in ('created','starting','running','stopping'))",
    )
    .fetch_all(pool)
    .await?;
    for (id, owner_id) in rows {
        if let Err(error) = purge_one(pool, id, owner_id).await {
            tracing::warn!(kind = "side_orphan_purge_failed", conversation_id = %id, error = %crate::dberr::describe(&error), "orphan side chat purge failed");
        }
    }
    Ok(())
}

async fn purge_one(pool: &PgPool, id: Uuid, owner_id: Uuid) -> Result<(), sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    match crate::deletion::delete_side_in_tx(&mut tx, owner_id, id, Uuid::now_v7()).await {
        Ok(()) => tx.commit().await,
        Err(crate::deletion::DeleteError::Db(error)) => {
            let _ = tx.rollback().await;
            Err(error)
        }
        Err(_) => {
            let _ = tx.rollback().await;
            Ok(())
        }
    }
}
