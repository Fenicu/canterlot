use std::borrow::Cow;

use canterlot_proto::limits::{BLOCK_FINAL_INLINE_MAX_BYTES, MAX_BLOCK_DELTA_BYTES};
use canterlot_proto::worker::v1::{
    BlockDelta, BlockFinal, BlockIncomplete, BlockStarted, JournalClosed,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::events::{self, NewEvent, Scope};

pub struct ExecutionRef {
    pub execution_id: Uuid,
    pub conversation_id: Uuid,
    pub machine_id: Uuid,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BlockOutcome {
    Applied,
    Ignored(BlockIgnored),
    Diagnosed(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum BlockIgnored {
    StaleRevision,
    AfterFinal,
    UnknownBlock,
}

pub fn checksum(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

pub(crate) fn replace_nul(text: &mut String) {
    if let Cow::Owned(replaced) = without_nul(text) {
        *text = replaced;
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// PostgreSQL не принимает U+0000 ни в `text`, ни в `jsonb`, а отказ в одной записи
/// повторялся бы вечно и держал поток данных всей машины.
pub(crate) fn without_nul(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', "\u{fffd}"))
    } else {
        Cow::Borrowed(text)
    }
}

fn id(value: &str) -> Result<Uuid, sqlx::Error> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid block reference".into()))
}
fn optional_id(value: &str) -> Result<Option<Uuid>, sqlx::Error> {
    if value.is_empty() {
        Ok(None)
    } else {
        id(value).map(Some)
    }
}
fn rev(value: u64) -> Result<i64, sqlx::Error> {
    i64::try_from(value).map_err(|_| sqlx::Error::InvalidArgument("invalid block revision".into()))
}

#[derive(sqlx::FromRow)]
struct Block {
    rev: i64,
    state: String,
    revision_gap: bool,
    kind: String,
    checksum: Option<String>,
}
async fn load(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    block_id: Uuid,
) -> Result<Option<Block>, sqlx::Error> {
    sqlx::query_as("select b.rev, b.state, b.kind, b.revision_gap, b.checksum from blocks b join executions e on e.id = b.execution_id join conversations c on c.id = e.conversation_id where b.block_id = $1 and b.execution_id = $2 and b.conversation_id = $3 and c.machine_id = $4 for update of b")
        .bind(block_id).bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_optional(conn).await
}
async fn emit(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    kind: &'static str,
    payload: Value,
    correlation_id: Uuid,
) -> Result<events::StoredEvent, sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind,
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload,
            correlation_id,
        },
    )
    .await
}

/// Событие старта пишется раньше места блока в ленте: поздняя запись отгороженного
/// исполнения отмечается после того, как место назначено.
async fn mark_rewound(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    block_id: Uuid,
    scope_seq: i64,
) -> Result<(), sqlx::Error> {
    let mark = crate::rewinds::block_mark(conn, run.conversation_id, block_id).await?;
    crate::rewinds::mark_event_in_tx(conn, run.conversation_id, scope_seq, mark).await
}

pub(crate) fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// Подтверждённая ревизия согласия, с которой главный ответ действительно получил
/// инструкцию подсказки. Проверяются все привязки сразу: положительное поле блока,
/// принятый обычный ввод владельца, его команда и запуск того же исполнения и поколения
/// с ровно той же ревизией. Попытка запуска доказательством не служит: настоящий
/// `start_execution` хаб ставит с нулём и выдача его не увеличивает, в отличие от
/// `deliver_input`, чья положительная попытка обязательна. Любое расхождение или
/// позднее принятие даёт `None`: ответ остаётся обычным текстом, а чат не отклоняется.
async fn confirmed_inline_revision(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    input: Option<Uuid>,
    fact: &BlockStarted,
    main_assistant_text: bool,
) -> Result<Option<i64>, sqlx::Error> {
    if !main_assistant_text || fact.inline_suggestion_revision == 0 {
        return Ok(None);
    }
    let Ok(claimed) = i64::try_from(fact.inline_suggestion_revision) else {
        return Ok(None);
    };
    if claimed <= 0 {
        return Ok(None);
    }
    let Some(input) = input else {
        return Ok(None);
    };
    let found: Option<i32> = sqlx::query_scalar(
        "select 1
           from commands delivered
           join inputs i on i.command_id = delivered.id
           join executions e on e.id = delivered.execution_id
           join lateral (
               -- Только типизированное число: строка, null или объект в метаданных
               -- не должны ни сломать разбор, ни выдать себя за ревизию.
               select start.payload->>'inline_suggestion_revision' as revision
                 from commands start
                where start.execution_id = e.id
                  and start.machine_id = delivered.machine_id
                  and start.conversation_id = delivered.conversation_id
                  and start.kind = 'start_execution'
                  and start.execution_generation = e.generation
                  and jsonb_typeof(start.payload->'inline_suggestion_revision') = 'number'
                order by start.created_at desc
                limit 1
           ) requested on true
          where delivered.id = $1
            and delivered.kind = 'deliver_input'
            and delivered.machine_id = $2
            and delivered.execution_id = $3
            and delivered.conversation_id = $4
            and delivered.execution_generation = e.generation
            and delivered.dispatch_attempt > 0
            and e.conversation_id = $4
            and i.conversation_id = $4
            and i.state = 'accepted'
            and i.agent_confirmed_at is not null
            and i.direct_owner_input
            and requested.revision = $5",
    )
    .bind(input)
    .bind(run.machine_id)
    .bind(run.execution_id)
    .bind(run.conversation_id)
    .bind(claimed.to_string())
    .fetch_optional(conn)
    .await?;
    Ok(found.map(|_| claimed))
}

// Зарезервированный формат ошибки. Не сохраняем незнакомый тег или
// противоречивое завершение и не оставляем прежнюю временную причину.
fn checked_summary<'a>(kind: &str, start: Option<&str>, summary: &'a str) -> &'a str {
    if kind == "error"
        && (summary.starts_with("codex:") || start.is_some_and(|s| s.starts_with("codex:")))
        && (start.is_some_and(|s| s != summary)
            || canterlot_proto::codex_failure::Diagnosis::parse(summary).is_none())
    {
        return "codex:v1:other";
    }
    summary
}

pub async fn start_block(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &BlockStarted,
    correlation_id: Uuid,
) -> Result<BlockOutcome, sqlx::Error> {
    let block_id = id(&fact.block_id)?;
    let owner: Option<Uuid> =
        sqlx::query_scalar("select execution_id from blocks where block_id = $1")
            .bind(block_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(owner) = owner {
        // Живой блок хода с id из другого исполнения — повтор id адаптером: без записи
        // в журнале ответ пропадает бесследно. Без ввода молчим: OpenCode после
        // продолжения намеренно присылает историю заново с прежними id.
        if owner != run.execution_id && !fact.input_command_id.is_empty() {
            tracing::warn!(
                %block_id,
                execution_id = %run.execution_id,
                owner_execution_id = %owner,
                "block id already belongs to another execution, block dropped"
            );
        }
        return Ok(BlockOutcome::Ignored(BlockIgnored::UnknownBlock));
    }
    if !matches!(
        fact.kind.as_str(),
        "text" | "reasoning" | "tool_call" | "tool_result" | "warning" | "error"
    ) {
        return Err(sqlx::Error::InvalidArgument("invalid block kind".into()));
    }
    let input = optional_id(&fact.input_command_id)?;
    let parent = optional_id(&fact.parent_block_id)?;
    // Происхождение принимается только у основного видимого текста: без родителя и от
    // основного агента. Повтор блока и старые записи признак не повышают.
    let main_assistant_text = fact.main_assistant_text
        && fact.kind == "text"
        && parent.is_none()
        && crate::agents::is_main_agent(&fact.agent);
    // Подтверждение установленной инструкции принимается только у достоверного
    // главного текста: иначе поле блока остаётся пустым, а ответ — обычным.
    let inline_suggestion_revision =
        confirmed_inline_revision(conn, run, input, fact, main_assistant_text).await?;
    let summary = checked_summary(&fact.kind, None, &fact.summary);
    let inserted = sqlx::query("insert into blocks (block_id, execution_id, conversation_id, kind, state, rev, input_command_id, parent_block_id, agent, model, tool_name, summary, approved_by, main_assistant_text, inline_suggestion_revision, line_count) select $1, e.id, e.conversation_id, $4, 'streaming', $5, $6, $7, $9, $10, nullif($11,''), nullif($12,''), nullif($13,''), $14, $15, case when $4='tool_result' then 0 end from executions e join conversations c on c.id = e.conversation_id where e.id = $2 and c.id = $3 and c.machine_id = $8 and ($6::uuid is null or exists (select 1 from commands cmd where cmd.id = $6 and cmd.execution_id = e.id and cmd.conversation_id = e.conversation_id and cmd.machine_id = $8 and cmd.kind in ('deliver_input','go_input'))) and ($7::uuid is null or exists (select 1 from blocks b where b.block_id = $7 and b.conversation_id = e.conversation_id)) on conflict (block_id) do nothing")
        .bind(block_id).bind(run.execution_id).bind(run.conversation_id).bind(&fact.kind).bind(rev(fact.rev)?).bind(input).bind(parent).bind(run.machine_id).bind(if fact.agent.is_empty(){"main"}else{&fact.agent}).bind(&fact.model).bind(&fact.tool_name).bind(summary).bind(&fact.approved_by).bind(main_assistant_text).bind(inline_suggestion_revision).execute(&mut *conn).await?.rows_affected();
    if inserted == 0 {
        return Ok(BlockOutcome::Ignored(BlockIgnored::UnknownBlock));
    }
    // Модель доказывают только порождённые ею блоки основного агента: результат
    // инструмента — вывод, и модель ребёнка в нём не меняет модель основного хода.
    if crate::agents::is_main_agent(&fact.agent)
        && matches!(fact.kind.as_str(), "text" | "reasoning" | "tool_call")
    {
        crate::model_resolution::observe(conn, run, &fact.model, correlation_id).await?;
    }
    let event = emit(conn, run, "block_started", json!({"block_id": block_id, "rev": fact.rev, "kind": fact.kind, "input_command_id": input, "parent_block_id": parent, "agent": if fact.agent.is_empty(){"main"}else{&fact.agent}, "model": fact.model, "tool_name": non_empty(&fact.tool_name), "summary": non_empty(summary), "approved_by": non_empty(&fact.approved_by), "main_assistant_text": main_assistant_text}), correlation_id).await?;
    sqlx::query("update blocks set created_seq=$2,created_at=$3 where block_id=$1")
        .bind(block_id)
        .bind(event.scope_seq)
        .bind(event.committed_at)
        .execute(&mut *conn)
        .await?;
    mark_rewound(conn, run, block_id, event.scope_seq).await?;
    Ok(BlockOutcome::Applied)
}

pub async fn apply_delta(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &BlockDelta,
    correlation_id: Uuid,
) -> Result<BlockOutcome, sqlx::Error> {
    if fact.append.len() > MAX_BLOCK_DELTA_BYTES {
        return Err(sqlx::Error::InvalidArgument("block delta limit".into()));
    }
    let block_id = id(&fact.block_id)?;
    let Some(block) = load(conn, run, block_id).await? else {
        return Ok(BlockOutcome::Ignored(BlockIgnored::UnknownBlock));
    };
    if block.state != "streaming" {
        return Ok(BlockOutcome::Ignored(BlockIgnored::AfterFinal));
    }
    let next = rev(fact.rev)?;
    if next <= block.rev {
        return Ok(BlockOutcome::Ignored(BlockIgnored::StaleRevision));
    }
    if rev(fact.base_rev)? != block.rev {
        sqlx::query("update blocks set revision_gap = true where block_id = $1")
            .bind(block_id)
            .execute(&mut *conn)
            .await?;
        emit(conn, run, "block_revision_gap", json!({"block_id": block_id, "current_rev": block.rev, "base_rev": fact.base_rev, "rev": fact.rev}), correlation_id).await?;
        return Ok(BlockOutcome::Diagnosed("block_revision_gap"));
    }
    let append = without_nul(&fact.append);
    let raw = matches!(append, Cow::Owned(_)).then_some(fact.append.as_bytes());
    sqlx::query("insert into block_chunks (block_id, seq, text, raw) values ($1, $2, $3, $4)")
        .bind(block_id)
        .bind(next)
        .bind(append.as_ref())
        .bind(raw)
        .execute(&mut *conn)
        .await?;
    sqlx::query("update blocks set rev = $2, line_count = case when kind='tool_result' then coalesce(line_count,0)+$3 else line_count end, updated_at = clock_timestamp() where block_id = $1")
        .bind(block_id)
        .bind(next)
        .bind(append.bytes().filter(|b| *b==b'\n').count() as i32)
        .execute(&mut *conn)
        .await?;
    emit(
        conn,
        run,
        "block_delta",
        json!({"block_id": block_id, "base_rev": fact.base_rev, "rev": fact.rev, "append": append}),
        correlation_id,
    )
    .await?;
    Ok(BlockOutcome::Applied)
}

pub async fn finalize(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &BlockFinal,
    correlation_id: Uuid,
) -> Result<BlockOutcome, sqlx::Error> {
    if fact.text.len() > BLOCK_FINAL_INLINE_MAX_BYTES {
        return Err(sqlx::Error::InvalidArgument("block final limit".into()));
    }
    let block_id = id(&fact.block_id)?;
    let Some(block) = load(conn, run, block_id).await? else {
        return Ok(BlockOutcome::Ignored(BlockIgnored::UnknownBlock));
    };
    let text = without_nul(&fact.text);
    let accumulated = read_text(conn, block_id).await?;
    let content: &str = if fact.text_omitted {
        &accumulated
    } else {
        &text
    };
    let expected = stored_checksum(conn, block_id, fact, content).await?;
    if block.state == "final" {
        if block.checksum.as_deref() == Some(expected.as_str()) {
            return Ok(BlockOutcome::Ignored(BlockIgnored::AfterFinal));
        }
        emit(
            conn,
            run,
            "block_conflicting_final",
            json!({"block_id": block_id, "rev": fact.rev}),
            correlation_id,
        )
        .await?;
        return Ok(BlockOutcome::Diagnosed("block_conflicting_final"));
    }
    // Даже внутри CASE чтение summary в load потребовало бы прав на столбец для
    // каждой дельты. Сверяем диагноз только у уже заблокированной строки ошибки.
    let initial: Option<String> = if block.kind == "error" {
        sqlx::query_scalar("select summary from blocks where block_id = $1")
            .bind(block_id)
            .fetch_one(&mut *conn)
            .await?
    } else {
        None
    };
    let summary = checked_summary(&block.kind, initial.as_deref(), &fact.summary);
    // Без дельт накопленного текста нет, сверять его не с чем: у малого финала текст приходит целиком.
    let accumulated_known = fact.text_omitted || !accumulated.is_empty();
    let accumulated_checksum = checksum(&accumulated);
    let mismatch =
        checksum(content) != expected || (accumulated_known && accumulated_checksum != expected);
    // Строка и байты нужны истории на каждой странице; считаются один раз при закрытии.
    let line_count = content.bytes().filter(|b| *b == b'\n').count() as i32
        + i32::from(!content.is_empty() && !content.ends_with('\n'));
    let content_bytes = content.len() as i64;
    // Закрытие пишет строку блока одним UPDATE: выражение индекса поиска считается один раз.
    let raw = sealed_raw_checksum(conn, block_id).await?;
    if fact.text_omitted && (block.revision_gap || mismatch) {
        if mismatch {
            emit(
                conn,
                run,
                "block_checksum_mismatch",
                json!({"block_id": block_id, "rev": fact.rev}),
                correlation_id,
            )
            .await?;
        }
        let event = emit(
            conn,
            run,
            "block_incomplete",
            json!({"block_id": block_id, "rev": fact.rev, "reason": "revision_gap"}),
            correlation_id,
        )
        .await?;
        let sql = format!(
            "update blocks set content = $2, rev = $3, state = 'incomplete', checksum = null, incomplete_reason = 'revision_gap', updated_at = clock_timestamp(), finished_at = $4, summary = coalesce(nullif($5, ''), summary), line_count = $6, content_bytes = $7{} where block_id = $1",
            raw_assignment(&raw, 8)
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(block_id)
            .bind(content)
            .bind(rev(fact.rev)?)
            .bind(event.committed_at)
            .bind(summary)
            .bind(line_count)
            .bind(content_bytes);
        if let Some(raw) = raw {
            query = query.bind(raw);
        }
        query.execute(&mut *conn).await?;
        delete_chunks(conn, block_id).await?;
        return Ok(BlockOutcome::Diagnosed(if mismatch {
            "block_checksum_mismatch"
        } else {
            "block_revision_gap"
        }));
    }
    let event = {
        // Клиент, получивший все дельты, уже держит текст: финал несёт только checksum.
        // Без дельт, при разрыве ревизий или у пропуска воркера текст остаётся в событии.
        let covered = !fact.text_omitted
            && !block.revision_gap
            && !mismatch
            && accumulated_checksum == expected;
        let mut payload = json!({"block_id": block_id, "rev": fact.rev, "checksum": expected, "text_omitted": covered || fact.text_omitted, "summary": non_empty(summary)});
        if !covered {
            // Пропуск воркера хранится старым видом: пустой текст и признак, без восполнения.
            payload["text"] = json!(if fact.text_omitted { "" } else { text.as_ref() });
        }
        emit(conn, run, "block_final", payload, correlation_id).await?
    };
    let sql = format!(
        "update blocks set content = $2, rev = $3, state = 'final', checksum = $4, incomplete_reason = null, updated_at = clock_timestamp(), finished_at = $5, summary = coalesce(nullif($6, ''), summary), line_count = $7, content_bytes = $8{} where block_id = $1",
        raw_assignment(&raw, 9)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(block_id)
        .bind(content)
        .bind(rev(fact.rev)?)
        .bind(&expected)
        .bind(event.committed_at)
        .bind(summary)
        .bind(line_count)
        .bind(content_bytes);
    if let Some(raw) = raw {
        query = query.bind(raw);
    }
    query.execute(&mut *conn).await?;
    delete_chunks(conn, block_id).await?;
    if mismatch {
        emit(
            conn,
            run,
            "block_checksum_mismatch",
            json!({"block_id": block_id, "rev": fact.rev}),
            correlation_id,
        )
        .await?;
        return Ok(BlockOutcome::Diagnosed("block_checksum_mismatch"));
    }
    Ok(BlockOutcome::Applied)
}

/// Воркер считает сумму по своему тексту, а хаб хранит текст без NUL, и браузер сверяет его.
/// Верная сумма оригинала становится суммой сохранённого текста, неверная остаётся расхождением.
async fn stored_checksum(
    conn: &mut PgConnection,
    block_id: Uuid,
    fact: &BlockFinal,
    stored: &str,
) -> Result<String, sqlx::Error> {
    let original = if fact.text_omitted {
        raw_chunks_checksum(conn, block_id).await?
    } else {
        fact.text.contains('\0').then(|| checksum(&fact.text))
    };
    Ok(if original.as_deref() == Some(fact.checksum.as_str()) {
        checksum(stored)
    } else {
        fact.checksum.clone()
    })
}

/// Сумма по дельтам блока в том виде, как их прислал воркер.
macro_rules! raw_checksum_sql {
    () => {
        "select encode(sha256(string_agg(coalesce(c.raw, convert_to(c.text, 'UTF8')), ''::bytea order by c.seq)), 'hex') from block_chunks c"
    };
}

/// Сумма дельт в том виде, как их прислал воркер; `None`, если ни одна не менялась.
/// У закрытого блока дельт уже нет, сумма сохранена при закрытии.
async fn raw_chunks_checksum(
    conn: &mut PgConnection,
    block_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(concat!(
        "select case when b.state = 'streaming' then (",
        raw_checksum_sql!(),
        " where c.block_id = b.block_id having bool_or(c.raw is not null))
         else b.raw_checksum end from blocks b where b.block_id = $1"
    ))
    .bind(block_id)
    .fetch_one(conn)
    .await
}

/// Сумма дельт в том виде, как их прислал воркер, для сверки повторного финала закрытого
/// блока; `None`, если ни одна дельта не менялась.
async fn sealed_raw_checksum(
    conn: &mut PgConnection,
    block_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let sum: Option<Option<String>> = sqlx::query_scalar(concat!(
        raw_checksum_sql!(),
        " where c.block_id = $1 having bool_or(c.raw is not null)"
    ))
    .bind(block_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(sum.flatten())
}

/// Сумма оригинала пишется, только если она есть: прежнее значение не читается, поэтому
/// закрытию не нужно право на чтение `raw_checksum`. Параметр с суммой идёт последним.
fn raw_assignment(raw: &Option<String>, parameter: usize) -> String {
    if raw.is_some() {
        format!(", raw_checksum = ${parameter}")
    } else {
        String::new()
    }
}

async fn delete_chunks(conn: &mut PgConnection, block_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("delete from block_chunks where block_id = $1")
        .bind(block_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Закрытый блок хранит текст в `content`: дельты больше не нужны, остаётся только сумма
/// оригинала с NUL для сверки повторного финала.
async fn seal_chunks(conn: &mut PgConnection, block_id: Uuid) -> Result<(), sqlx::Error> {
    if let Some(sum) = sealed_raw_checksum(conn, block_id).await? {
        sqlx::query("update blocks set raw_checksum = $2 where block_id = $1")
            .bind(block_id)
            .bind(sum)
            .execute(&mut *conn)
            .await?;
    }
    delete_chunks(conn, block_id).await
}

/// Дельты блоков, закрытых до того, как закрытие стало их удалять. Идёт по блокам пачками
/// по `batch` в отдельных транзакциях; возвращает число очищенных блоков.
pub async fn purge_sealed_chunks(pool: &sqlx::PgPool, batch: i64) -> Result<u64, sqlx::Error> {
    let mut after = Uuid::nil();
    let mut purged = 0;
    loop {
        let mut tx = crate::db::begin(pool).await?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "select b.block_id from blocks b
             where b.block_id > $1 and b.state <> 'streaming'
               and exists (select 1 from block_chunks c where c.block_id = b.block_id)
             order by b.block_id limit $2
             for update of b skip locked",
        )
        .bind(after)
        .bind(batch)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = ids.last().copied() else {
            return Ok(purged);
        };
        for id in &ids {
            seal_chunks(&mut tx, *id).await?;
        }
        tx.commit().await?;
        purged += ids.len() as u64;
        after = last;
    }
}

pub async fn mark_incomplete(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &BlockIncomplete,
    correlation_id: Uuid,
) -> Result<BlockOutcome, sqlx::Error> {
    let block_id = id(&fact.block_id)?;
    let Some(block) = load(conn, run, block_id).await? else {
        return Ok(BlockOutcome::Ignored(BlockIgnored::UnknownBlock));
    };
    if block.state != "streaming" {
        return Ok(BlockOutcome::Ignored(BlockIgnored::AfterFinal));
    }
    let raw = sealed_raw_checksum(conn, block_id).await?;
    let event = emit(
        conn,
        run,
        "block_incomplete",
        json!({"block_id": block_id, "rev": fact.rev, "reason": fact.reason}),
        correlation_id,
    )
    .await?;
    let sql = format!(
        "with t as materialized (
           select coalesce((select string_agg(text, '' order by seq) from block_chunks where block_id = $1), '') text
         )
         update blocks set content = t.text, state = 'incomplete', rev = $2, incomplete_reason = $3, updated_at = clock_timestamp(), finished_at = $4,
           line_count = (length(t.text) - length(replace(t.text, E'\\n', '')) + (t.text <> '' and right(t.text, 1) <> E'\\n')::int),
           content_bytes = octet_length(t.text){} from t where block_id = $1",
        raw_assignment(&raw, 5)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(block_id)
        .bind(rev(fact.rev)?)
        .bind(&fact.reason)
        .bind(event.committed_at);
    if let Some(raw) = raw {
        query = query.bind(raw);
    }
    query.execute(&mut *conn).await?;
    delete_chunks(conn, block_id).await?;
    Ok(BlockOutcome::Applied)
}

pub async fn close_journal(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &JournalClosed,
    correlation_id: Uuid,
) -> Result<u64, sqlx::Error> {
    let blocks: Vec<(Uuid, i64)> = sqlx::query_as("select b.block_id, b.rev from blocks b join conversations c on c.id = b.conversation_id where b.execution_id = $1 and b.conversation_id = $2 and c.machine_id = $3 and b.state = 'streaming' order by b.block_id for update of b")
        .bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_all(&mut *conn).await?;
    let count = blocks.len() as u64;
    for (block_id, rev) in blocks {
        mark_incomplete(
            conn,
            run,
            &BlockIncomplete {
                block_id: block_id.to_string(),
                rev: rev as u64,
                reason: fact.reason.clone(),
            },
            correlation_id,
        )
        .await?;
    }
    Ok(count)
}

pub async fn read_text(conn: &mut PgConnection, block_id: Uuid) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("select case when state = 'streaming' then coalesce((select string_agg(text, '' order by seq) from block_chunks where block_id = $1), '') else content end from blocks where block_id = $1")
        .bind(block_id).fetch_one(conn).await
}

// last_block_seq навсегда ограничивает исходный ответ для отчёта.
// Приписанным ходам нужна своя граница даже без расхода и без блоков.
// Это внутренняя отметка журнала, клиент получает только пропуск.
const CODEX_SEGMENT_END: &str = "codex_segment_end";

pub(crate) async fn close_codex_segment(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    command: Uuid,
    finish: i32,
) -> Result<(), sqlx::Error> {
    emit(
        conn,
        run,
        CODEX_SEGMENT_END,
        json!({"input_command_id":command,"finish":finish}),
        Uuid::now_v7(),
    )
    .await?;
    Ok(())
}

/// Для автоматического продолжения пригоден один закрытый блок главного хода.
/// Если отметка предыдущего сегмента уже вычищена, сравнение с NULL
/// исключит все блоки. Брать вместо неё границу первого хода опасно.
pub(crate) async fn codex_error(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    command: Uuid,
) -> Result<(String, String), sqlx::Error> {
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "select coalesce(b.content,''),coalesce(b.summary,''),b.state='final'
         from runs r join blocks b using(conversation_id,execution_id,input_command_id)
         where r.conversation_id=$1 and r.execution_id=$2 and r.input_command_id=$3
           and b.kind='error' and b.parent_block_id is null and b.agent=any($6)
           and b.created_seq > case when r.finish_count<=1 then coalesce(r.last_block_seq,0)
             else (select e.scope_seq from events e
                   where e.scope=$4 and e.execution_id=$2 and e.kind=$5
                     and e.payload->>'input_command_id'=$3::uuid::text
                     and e.payload->>'finish'=r.finish_count::text
                   order by e.scope_seq desc limit 1) end
         limit 2",
    )
    .bind(run.conversation_id)
    .bind(run.execution_id)
    .bind(command)
    .bind(
        Scope::Conversation {
            id: run.conversation_id,
        }
        .key(),
    )
    .bind(CODEX_SEGMENT_END)
    .bind(crate::agents::MAIN_AGENTS)
    .fetch_all(conn)
    .await?;
    let mut rows = rows.into_iter();
    Ok(match (rows.next(), rows.next()) {
        (Some((text, summary, true)), None) => (text, summary),
        _ => Default::default(),
    })
}

pub(crate) async fn last_error_text(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    command: Uuid,
) -> Result<String, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "select case when b.state='streaming'
                     then coalesce((select string_agg(ch.text,'' order by ch.seq)
                                    from block_chunks ch where ch.block_id=b.block_id),'')
                     else coalesce(b.content,'') end
         from blocks b
         where b.conversation_id=$1 and b.input_command_id=$2 and b.kind='error'
         order by b.created_seq desc nulls last,b.block_id desc limit 1",
    )
    .bind(conversation_id)
    .bind(command)
    .fetch_optional(conn)
    .await?
    .unwrap_or_default())
}
