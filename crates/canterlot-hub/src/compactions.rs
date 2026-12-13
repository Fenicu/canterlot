//! Durable timeline сжатий контекста и живой расход для индикатора.
//!
//! Эпизод сжатия делят старт и финиш с одним `id` от воркера: повторный старт не
//! дублирует, финиш без старта (переподключение) открывает и закрывает сразу.
//! Живой расход держится только последним на исполнение; итог хода главнее.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    blocks::ExecutionRef,
    events::{self, NewEvent, Scope},
};

/// Строка ленты сжатия.
#[derive(Serialize, ToSchema)]
pub struct CompactionView {
    pub id: Uuid,
    pub trigger: String,
    pub pre_tokens: Option<i64>,
    /// `None` — сжатие ещё идёт.
    pub ok: Option<bool>,
    pub created_seq: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
    /// Откат, скрывший эту запись; пусто у видимой.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewound_by: Option<Uuid>,
}

fn invalid(what: &str) -> sqlx::Error {
    sqlx::Error::InvalidArgument(format!("invalid compaction fact: {what}"))
}

fn time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Последний известный расход контекста разговора для индикатора: живое исполнение
/// или свежий законченный ход. `None` — данных ещё нет, индикатор скрыт.
#[derive(Serialize, ToSchema)]
pub struct ContextSnapshot {
    pub tokens: i64,
    pub window_tokens: Option<i64>,
}

pub(crate) async fn latest_context(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<ContextSnapshot>, sqlx::Error> {
    let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "select context_tokens, context_window_tokens from executions
         where conversation_id = $1
         order by generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    // Свежее исполнение без размера — это сжатие с неизвестным итогом: старое значение
    // не возвращаем, иначе индикатор оживёт после перезагрузки. Ноль в легаси-строке —
    // отсутствие измерения, а не расход; неположительное окно — неизвестное окно.
    Ok(row.and_then(|(tokens, window_tokens)| {
        tokens
            .filter(|tokens| *tokens > 0)
            .map(|tokens| ContextSnapshot {
                tokens,
                window_tokens: window_tokens.filter(|window| *window > 0),
            })
    }))
}

/// Сжатия страницы ленты одним запросом.
pub(crate) async fn compaction_views(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, CompactionView>, sqlx::Error> {
    let rows = sqlx::query(
        "select c.*, e.state as execution_state,
           canterlot_rewound_item(c.conversation_id, c.created_seq, c.execution_id) rewound_by
         from compactions c join executions e on e.id = c.execution_id
         where c.id = any($1)",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    let mut views = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let created: DateTime<Utc> = row.try_get("created_at")?;
        let finished: Option<DateTime<Utc>> = row.try_get("finished_at")?;
        let mut ok: Option<bool> = row.try_get("ok")?;
        // Строка, оставшаяся от версии до исправления, не должна идти вечно.
        if ok.is_none()
            && matches!(
                row.try_get::<String, _>("execution_state")?.as_str(),
                "stopped" | "failed"
            )
        {
            ok = Some(false);
        }
        views.insert(
            id,
            CompactionView {
                id,
                trigger: row.try_get("trigger")?,
                pre_tokens: row.try_get("pre_tokens")?,
                ok,
                created_seq: row
                    .try_get::<Option<i64>, _>("created_seq")?
                    .map(|seq| seq.to_string()),
                created_at: time(created),
                finished_at: finished.map(time),
                rewound_by: row.try_get("rewound_by")?,
            },
        );
    }
    Ok(views)
}

fn execution_of(fact_execution: &str, run: &ExecutionRef) -> Result<(), sqlx::Error> {
    if fact_execution
        .parse::<Uuid>()
        .map_err(|_| invalid("execution id"))?
        != run.execution_id
    {
        return Err(invalid("foreign execution"));
    }
    Ok(())
}

/// Факт воркера `CompactionEvent`: старт открывает эпизод, финиш закрывает.
/// Возвращает `true`, когда запись дублирует уже виденное и событие не нужно.
pub async fn apply_event(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &canterlot_proto::worker::v1::CompactionEvent,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let id = fact.id.parse::<Uuid>().map_err(|_| invalid("id"))?;
    execution_of(&fact.execution_id, run)?;
    let trigger = if fact.manual { "manual" } else { "auto" };
    if fact.started {
        let inserted: Option<bool> = sqlx::query_scalar(
            "insert into compactions (id, conversation_id, execution_id, trigger)
             values ($1, $2, $3, $4) on conflict (id) do nothing returning true",
        )
        .bind(id)
        .bind(run.conversation_id)
        .bind(run.execution_id)
        .bind(trigger)
        .fetch_optional(&mut *conn)
        .await?;
        if inserted.is_none() {
            return Ok(true);
        }
        let event = events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: run.conversation_id,
                },
                kind: "compaction_started",
                conversation_id: Some(run.conversation_id),
                execution_id: Some(run.execution_id),
                payload: serde_json::json!({"id": id, "trigger": trigger}),
                correlation_id,
            },
        )
        .await?;
        sqlx::query("update compactions set created_seq = $2 where id = $1")
            .bind(id)
            .bind(event.scope_seq)
            .execute(&mut *conn)
            .await?;
    } else {
        let pre_tokens: Option<i64> = if fact.pre_tokens > 0 {
            Some(i64::try_from(fact.pre_tokens).map_err(|_| invalid("pre tokens"))?)
        } else {
            None
        };
        let updated = sqlx::query(
            "update compactions set ok = $2,
             pre_tokens = coalesce($3, pre_tokens),
             finished_at = coalesce(finished_at, now())
             where id = $1 and ok is null",
        )
        .bind(id)
        .bind(fact.ok)
        .bind(pre_tokens)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if updated == 0 {
            // Финиш без старта (переподключение) открывает и закрывает сразу;
            // повторный финиш того же эпизода — дубль.
            let exists: bool =
                sqlx::query_scalar("select exists(select 1 from compactions where id = $1)")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?;
            if exists {
                return Ok(true);
            }
            sqlx::query(
                "insert into compactions
                 (id, conversation_id, execution_id, trigger, pre_tokens, ok, finished_at)
                 values ($1, $2, $3, $4, $5, $6, now())",
            )
            .bind(id)
            .bind(run.conversation_id)
            .bind(run.execution_id)
            .bind(trigger)
            .bind(pre_tokens)
            .bind(fact.ok)
            .execute(&mut *conn)
            .await?;
        }
        let event = events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: run.conversation_id,
                },
                kind: "compaction_finished",
                conversation_id: Some(run.conversation_id),
                execution_id: Some(run.execution_id),
                payload: serde_json::json!({"id": id, "trigger": trigger, "ok": fact.ok}),
                correlation_id,
            },
        )
        .await?;
        sqlx::query("update compactions set created_seq = coalesce(created_seq, $2) where id = $1")
            .bind(id)
            .bind(event.scope_seq)
            .execute(&mut *conn)
            .await?;
    }
    Ok(false)
}

/// Открытые эпизоды исполнения закрываются отказом: итога от CLI уже не будет.
/// Открытый чат узнаёт об этом событием, перечитанный — строкой истории.
pub(crate) async fn close_open(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let closed: Vec<(Uuid, String)> = sqlx::query_as(
        "update compactions set ok = false, finished_at = coalesce(finished_at, now())
         where execution_id = $1 and ok is null
         returning id, trigger",
    )
    .bind(execution_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, trigger) in closed {
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: conversation_id,
                },
                kind: "compaction_finished",
                conversation_id: Some(conversation_id),
                execution_id: Some(execution_id),
                payload: serde_json::json!({"id": id, "trigger": trigger, "ok": false}),
                correlation_id,
            },
        )
        .await?;
    }
    Ok(())
}

/// Живой расход контекста: измерение с токенами задаёт окно как есть — без окна оно
/// неизвестно и прежнее окно другой модели не годится. Исключение одно: Claude живой
/// прогресс окно не называет вовсе (0 во всех образцах), а настоящую пару даёт только
/// итог хода, поэтому его образец без окна сохраняет окно этого же исполнения.
/// Нулевой размер после сжатия гасит токены, окно при этом не трогаем.
pub async fn apply_progress(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &canterlot_proto::worker::v1::ContextProgress,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    execution_of(&fact.execution_id, run)?;
    let tokens = u64_to_tokens(fact.context_tokens)?;
    let window = u64_to_tokens(fact.context_window_tokens)?;
    let keep_window =
        tokens.is_some() && window.is_none() && claude_keeps_window(conn, run).await?;
    store_context(conn, run, tokens, window, keep_window, correlation_id).await?;
    Ok(false)
}

/// Окно в строке исполнения всегда принадлежит её нынешней модели: доказанная смена
/// модели гасит расход сразу в `model_resolution::observe`, поэтому сохранению здесь
/// мешает только чужой харнесс. Историю по событиям не читаем: журнал прорежаем, а
/// гашение нулевым образцом выглядело бы там старым окном.
async fn claude_keeps_window(
    conn: &mut PgConnection,
    run: &ExecutionRef,
) -> Result<bool, sqlx::Error> {
    let harness: Option<String> =
        sqlx::query_scalar("select harness from conversations where id = $1")
            .bind(run.conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(harness.as_deref() == Some("claude_code"))
}

/// Доказанная смена модели гасит расход прежней модели целиком. Известного расхода
/// нет — события тоже нет: клиенту нечего показывать и нечего гасить.
pub(crate) async fn invalidate_context(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let known: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "select context_tokens, context_window_tokens from executions where id = $1",
    )
    .bind(run.execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((tokens, window)) = known else {
        return Ok(());
    };
    if tokens.is_none() && window.is_none() {
        return Ok(());
    }
    sqlx::query(
        "update executions set context_tokens = null, \
         context_window_tokens = null, updated_at = now() where id = $1",
    )
    .bind(run.execution_id)
    .execute(&mut *conn)
    .await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "context_changed",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload: serde_json::json!({"tokens": null, "window_tokens": null}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// Итог хода — авторитетный расход: зеркалит `runs` в исполнение и сообщает ленте.
/// Нулевой итог данных не несёт: значение не трогаем.
pub async fn note_turn_context(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    fact: &canterlot_proto::worker::v1::RunFinished,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if fact.context_tokens == 0 {
        return Ok(true);
    }
    // Итог хода окно задаёт как есть всегда: молчание здесь — неизвестное окно.
    store_context(
        conn,
        run,
        u64_to_tokens(fact.context_tokens)?,
        u64_to_tokens(fact.context_window_tokens)?,
        false,
        correlation_id,
    )
    .await?;
    Ok(false)
}

fn u64_to_tokens(value: u64) -> Result<Option<i64>, sqlx::Error> {
    if value == 0 {
        return Ok(None);
    }
    i64::try_from(value)
        .map(Some)
        .map_err(|_| invalid("context tokens"))
}

async fn store_context(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    tokens: Option<i64>,
    window: Option<i64>,
    keep_window: bool,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Гашение без токенов окно не трогает; образец с сохранением — тоже; иначе
    // новое измерение окно задаёт целиком, включая неизвестное.
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "update executions set context_tokens = $2,
         context_window_tokens = case when $2::bigint is null or $4
           then coalesce($3, context_window_tokens) else $3 end,
         updated_at = now() where id = $1
         returning context_tokens, context_window_tokens",
    )
    .bind(run.execution_id)
    .bind(tokens)
    .bind(window)
    .bind(keep_window)
    .fetch_one(&mut *conn)
    .await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "context_changed",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload: serde_json::json!({"tokens": row.0, "window_tokens": row.1}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}
