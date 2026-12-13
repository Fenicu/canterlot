//! Конкретная модель за псевдонимом. Claude Code принимает `fable[1m]` или `opus`
//! и сам выбирает версию: её называет `system/init` и каждое сообщение ассистента,
//! а воркер кладёт её в `BlockStarted.model`. Codex и OpenCode называют модель
//! полностью, у них просьба и результат совпадают.
//!
//! Первый блок основного агента в исполнении записывает пару «просили — получили»
//! в `executions`, а для псевдонима ещё и последнее наблюдение на машине
//! (`model_resolutions`) с прежним значением, если оно сменилось.
//!
//! Псевдоним может отдать и более старую версию. Поэтому смена конкретной модели
//! сессии оставляет строку в ленте (`model_changes`), а исполнение помнит, с чем
//! сравнивать своё разрешение (`model_previous`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{PgConnection, Row};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    blocks::ExecutionRef,
    conversations::time,
    events::{self, NewEvent, Scope},
};

/// Семейства Claude: псевдоним семейства не может разрешиться в чужое семейство.
const CLAUDE_FAMILIES: &[&str] = &["opus", "sonnet", "haiku", "fable"];

fn base(model: &str) -> &str {
    model.trim_suffix("[1m]")
}

/// Куда сменилась конкретная модель.
#[derive(Serialize, Deserialize, ToSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelDirection {
    Upgrade,
    Downgrade,
    Unknown,
}

impl ModelDirection {
    fn as_str(self) -> &'static str {
        match self {
            Self::Upgrade => "upgrade",
            Self::Downgrade => "downgrade",
            Self::Unknown => "unknown",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "upgrade" => Self::Upgrade,
            "downgrade" => Self::Downgrade,
            _ => Self::Unknown,
        }
    }
}

/// Семейство и версия из `claude-<семейство>-<старшая>[-<младшая>][-<дата>]`.
fn claude_version(model: &str) -> Option<(&str, (u32, u32))> {
    // Дата из восьми цифр версией не является, поэтому часть версии не длиннее двух.
    fn number(part: &str) -> Option<u32> {
        ((1..=2).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    }
    let mut parts = base(model).strip_prefix("claude-")?.split('-');
    let family = parts
        .next()
        .filter(|f| !f.is_empty() && f.bytes().all(|byte| byte.is_ascii_lowercase()))?;
    let major = number(parts.next()?)?;
    let is_date = |part: &str| part.len() == 8 && part.bytes().all(|byte| byte.is_ascii_digit());
    let mut rest = parts.peekable();
    let minor = match rest.peek() {
        Some(part) if !is_date(part) => number(rest.next()?)?,
        _ => 0,
    };
    match (rest.next(), rest.next()) {
        (None, _) => Some((family, (major, minor))),
        (Some(date), None) if is_date(date) => Some((family, (major, minor))),
        _ => None,
    }
}

/// Сравнить можно только две версии одного семейства Claude.
pub fn direction(previous: &str, resolved: &str) -> ModelDirection {
    match (claude_version(previous), claude_version(resolved)) {
        (Some((from_family, from)), Some((to_family, to))) if from_family == to_family => {
            match to.cmp(&from) {
                std::cmp::Ordering::Greater => ModelDirection::Upgrade,
                std::cmp::Ordering::Less => ModelDirection::Downgrade,
                std::cmp::Ordering::Equal => ModelDirection::Unknown,
            }
        }
        _ => ModelDirection::Unknown,
    }
}

/// Пара «просили — получили» правдоподобна. Модель сессии меняется между ходами,
/// а блок прежней модели может прийти уже после смены: такой блок ничего не
/// записывает. `opusplan` разрешается в разные модели по режиму и не записывается.
pub fn consistent(requested: &str, resolved: &str) -> bool {
    let requested = base(requested);
    let resolved = base(resolved);
    if resolved.is_empty() || resolved == "<synthetic>" || requested == "opusplan" {
        return false;
    }
    match CLAUDE_FAMILIES.iter().find(|family| **family == requested) {
        Some(family) => resolved.contains(family),
        None => true,
    }
}

/// Просьба — псевдоним, а не полное имя: ему есть смысл помнить разрешение.
fn is_alias(requested: &str, resolved: &str) -> bool {
    !requested.is_empty() && base(requested) != base(resolved)
}

/// Первый блок основного агента с моделью записывает разрешение исполнения.
/// Следующие блоки того же исполнения с той же парой ничего не пишут. Вызывается до
/// публикации самого блока: строка о смене встаёт в ленте перед ним.
pub async fn observe(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    resolved: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(row) = sqlx::query(
        "select c.model, c.harness, e.model_requested, e.model_resolved, e.generation \
         from executions e join conversations c on c.id = e.conversation_id where e.id = $1",
    )
    .bind(run.execution_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(());
    };
    let requested: String = row.try_get("model")?;
    let harness: String = row.try_get("harness")?;
    let stored_requested: Option<String> = row.try_get("model_requested")?;
    let stored_resolved: Option<String> = row.try_get("model_resolved")?;
    if !consistent(&requested, resolved)
        || (stored_requested.as_deref() == Some(requested.as_str())
            && stored_resolved.as_deref() == Some(resolved))
    {
        return Ok(());
    }
    // Запись прежнего исполнения, дошедшая после хода более нового, — тоже опоздавшая:
    // иначе она «вернула» бы прежнюю версию и в ленте, и на машине.
    let late: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id = $1 \
         and generation > $2 and model_resolved is not null)",
    )
    .bind(run.conversation_id)
    .bind(row.try_get::<i64, _>("generation")?)
    .fetch_one(&mut *conn)
    .await?;
    if late {
        return Ok(());
    }
    let last: Option<String> = sqlx::query_scalar(
        "select model_resolved from executions where conversation_id = $1 \
         and model_resolved is not null order by generation desc limit 1",
    )
    .bind(run.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let previous = previous_resolution(conn, run, &harness, &requested, resolved).await?;
    sqlx::query(
        "update executions set model_requested = $2, model_resolved = $3, model_previous = $4 \
         where id = $1",
    )
    .bind(run.execution_id)
    .bind(&requested)
    .bind(resolved)
    .bind(previous)
    .execute(&mut *conn)
    .await?;
    if is_alias(&requested, resolved) {
        sqlx::query(
            "insert into model_resolutions (machine_id, harness, alias, resolved, observed_at) \
             values ($1, $2, $3, $4, clock_timestamp()) \
             on conflict (machine_id, harness, alias) do update set \
             previous = case when model_resolutions.resolved <> excluded.resolved \
               then model_resolutions.resolved else model_resolutions.previous end, \
             changed_at = case when model_resolutions.resolved <> excluded.resolved \
               then excluded.observed_at else model_resolutions.changed_at end, \
             resolved = excluded.resolved, observed_at = excluded.observed_at",
        )
        .bind(run.machine_id)
        .bind(&harness)
        .bind(&requested)
        .bind(resolved)
        .execute(&mut *conn)
        .await?;
    }
    if let Some(last) = last.filter(|last| last != resolved) {
        record_change(conn, run, &last, resolved, correlation_id).await?;
    }
    // Расход прежней конкретной модели чужому окну не принадлежит: гасится здесь же,
    // в той же транзакции. Первое разрешение исполнения (`stored_resolved` пуст) и
    // смена псевдонима при той же модели расход не трогают.
    let switched = stored_resolved
        .as_deref()
        .is_some_and(|old| old != resolved);
    if switched {
        crate::compactions::invalidate_context(conn, run, correlation_id).await?;
    }
    Ok(())
}

/// С чем сравнивать новое разрешение исполнения. Своя история сессии на этом псевдониме
/// главнее: пока модель та же, прежняя остаётся прежней. До первого хода на нём —
/// то, что псевдоним отдавал на машине. Читается до записи наблюдения.
async fn previous_resolution(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    harness: &str,
    requested: &str,
    resolved: &str,
) -> Result<Option<String>, sqlx::Error> {
    let own: Option<(String, Option<String>)> = sqlx::query_as(
        "select model_resolved, model_previous from executions where conversation_id = $1 \
         and model_resolved is not null and regexp_replace(model_requested, '\\[1m\\]$', '') = $2 \
         order by generation desc limit 1",
    )
    .bind(run.conversation_id)
    .bind(base(requested))
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((model, previous)) = own {
        return Ok(if model == resolved {
            previous
        } else {
            Some(model)
        });
    }
    if !is_alias(requested, resolved) {
        return Ok(None);
    }
    let machine: Option<(String, Option<String>)> = sqlx::query_as(
        "select resolved, previous from model_resolutions \
         where machine_id = $1 and harness = $2 and alias = $3",
    )
    .bind(run.machine_id)
    .bind(harness)
    .bind(requested)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(machine.and_then(|(model, previous)| {
        if model == resolved {
            previous
        } else {
            Some(model)
        }
    }))
}

/// Строка ленты о смене модели и её событие.
async fn record_change(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    previous: &str,
    resolved: &str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let id = Uuid::now_v7();
    let direction = direction(previous, resolved);
    let event = events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "session_model_changed",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload: json!({"id": id, "previous": previous, "resolved": resolved, "direction": direction}),
            correlation_id,
        },
    )
    .await?;
    sqlx::query(
        "insert into model_changes \
         (id, conversation_id, execution_id, previous, resolved, direction, created_seq, created_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(run.conversation_id)
    .bind(run.execution_id)
    .bind(previous)
    .bind(resolved)
    .bind(direction.as_str())
    .bind(event.scope_seq)
    .bind(event.committed_at)
    .execute(&mut *conn)
    .await?;
    let mark =
        crate::rewinds::item_mark(conn, run.conversation_id, event.scope_seq, run.execution_id)
            .await?;
    crate::rewinds::mark_event_in_tx(conn, run.conversation_id, event.scope_seq, mark).await?;
    Ok(())
}

/// Строка ленты: конкретная модель сессии сменилась.
#[derive(Serialize, ToSchema)]
pub struct ModelChangeView {
    pub id: Uuid,
    pub previous: String,
    pub resolved: String,
    pub direction: ModelDirection,
    pub created_seq: String,
    pub created_at: String,
    /// Откат, скрывший эту запись; пусто у видимой.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewound_by: Option<Uuid>,
}

/// Смены модели страницы ленты одним запросом.
pub(crate) async fn change_views(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, ModelChangeView>, sqlx::Error> {
    sqlx::query(
        "select *, canterlot_rewound_item(conversation_id, created_seq, execution_id) rewound_by
           from model_changes where id = any($1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(|row| {
        let id: Uuid = row.try_get("id")?;
        Ok((
            id,
            ModelChangeView {
                id,
                previous: row.try_get("previous")?,
                resolved: row.try_get("resolved")?,
                direction: ModelDirection::parse(row.try_get("direction")?),
                created_seq: row.try_get::<i64, _>("created_seq")?.to_string(),
                created_at: time(row.try_get("created_at")?),
                rewound_by: row.try_get("rewound_by")?,
            },
        ))
    })
    .collect()
}

/// С чем сравнивать текущую конкретную модель сессии.
#[derive(Serialize, Deserialize, ToSchema, Clone, Debug, PartialEq, Eq)]
pub struct PreviousResolution {
    /// Прежнее разрешение того же псевдонима.
    pub previous: String,
    /// Куда сменилась модель относительно него.
    pub direction: ModelDirection,
}

/// `None`, пока сравнивать не с чем.
pub fn compared(resolved: &str, previous: &str) -> Option<PreviousResolution> {
    (!resolved.is_empty() && !previous.is_empty() && resolved != previous).then(|| {
        PreviousResolution {
            previous: previous.to_owned(),
            direction: direction(previous, resolved),
        }
    })
}

/// Конкретная модель сессии для шапки и списка и то, с чем её сравнивать: последнее
/// исполнение на текущей модели сессии, а до первого такого хода — последнее
/// наблюдение псевдонима на машине. Пустая строка — неизвестно.
pub async fn conversation_resolved(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    requested: &str,
) -> Result<(String, String), sqlx::Error> {
    let found: Option<(String, Option<String>)> = sqlx::query_as(
        "select s.resolved, s.previous from conversations c cross join lateral ( \
           (select e.model_resolved resolved, e.model_previous previous, 0 rank from executions e \
              where e.conversation_id = c.id and e.model_requested = $2 \
              and e.model_resolved is not null order by e.generation desc limit 1) \
           union all \
           (select r.resolved, r.previous, 1 from model_resolutions r where r.machine_id = c.machine_id \
              and r.harness = c.harness and r.alias = $2) \
           order by rank limit 1) s \
         where c.id = $1",
    )
    .bind(conversation_id)
    .bind(requested)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(found
        .map(|(resolved, previous)| (resolved, previous.unwrap_or_default()))
        .unwrap_or_default())
}

/// Последнее разрешение псевдонима на машине.
#[derive(Serialize, ToSchema, Clone, Debug, PartialEq)]
pub struct ResolutionView {
    /// Конкретная модель, например `claude-fable-5-2`.
    pub model: String,
    pub observed_at: String,
    /// Прежнее разрешение, если псевдоним его сменил.
    pub previous: Option<String>,
    /// Когда псевдоним сменил разрешение.
    pub changed_at: Option<String>,
    /// Куда сменилась версия относительно прежней; пусто, пока смены не было.
    pub direction: Option<ModelDirection>,
}

/// Разрешения псевдонимов машины по `(harness, alias)`.
pub async fn machine_resolutions(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<HashMap<(String, String), ResolutionView>, sqlx::Error> {
    let rows = sqlx::query(
        "select harness, alias, resolved, observed_at, previous, changed_at \
         from model_resolutions where machine_id = $1",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            let model: String = row.try_get("resolved")?;
            let previous: Option<String> = row.try_get("previous")?;
            Ok((
                (row.try_get("harness")?, row.try_get("alias")?),
                ResolutionView {
                    direction: previous
                        .as_deref()
                        .map(|previous| direction(previous, &model)),
                    model,
                    observed_at: time(row.try_get("observed_at")?),
                    previous,
                    changed_at: row
                        .try_get::<Option<DateTime<Utc>>, _>("changed_at")?
                        .map(time),
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_alias_must_resolve_to_its_family() {
        assert!(consistent("fable[1m]", "claude-fable-5-2"));
        assert!(consistent("opus", "claude-opus-5-5"));
        assert!(!consistent("sonnet[1m]", "claude-opus-5-5"));
        assert!(!consistent("opusplan", "claude-opus-5-5"));
        assert!(!consistent("opus", "<synthetic>"));
        assert!(!consistent("opus", ""));
        assert!(consistent("gpt-6-luna", "gpt-6-luna"));
        assert!(consistent("", "claude-opus-5-5"));
    }

    #[test]
    fn full_names_are_not_aliases() {
        assert!(is_alias("fable[1m]", "claude-fable-5-2"));
        assert!(!is_alias("claude-opus-5-5[1m]", "claude-opus-5-5"));
        assert!(!is_alias("gpt-6-luna", "gpt-6-luna"));
        assert!(!is_alias("", "claude-opus-5-5"));
    }

    #[test]
    fn direction_compares_versions_within_a_family() {
        use ModelDirection::{Downgrade, Upgrade};
        assert_eq!(direction("claude-opus-5-5", "claude-opus-4-8"), Downgrade);
        assert_eq!(direction("claude-opus-4-8", "claude-opus-5-5"), Upgrade);
        assert_eq!(direction("claude-opus-5-2", "claude-opus-5-10"), Upgrade);
        assert_eq!(
            direction("claude-opus-5-5[1m]", "claude-opus-4-8"),
            Downgrade
        );
        // Датированные имена и старшая версия без младшей.
        assert_eq!(
            direction("claude-haiku-4-5-20251001", "claude-haiku-5-5"),
            Upgrade
        );
        assert_eq!(
            direction("claude-opus-4-1-20250805", "claude-opus-4-20250514"),
            Downgrade
        );
        assert_eq!(direction("claude-opus-5", "claude-opus-4-8"), Downgrade);
    }

    #[test]
    fn direction_is_unknown_without_comparable_versions() {
        use ModelDirection::Unknown;
        assert_eq!(direction("claude-opus-5-5", "claude-sonnet-4-5"), Unknown);
        assert_eq!(direction("gpt-6-sol", "gpt-5-sol"), Unknown);
        assert_eq!(
            direction("claude-3-5-sonnet-20241022", "claude-sonnet-4-5"),
            Unknown
        );
        assert_eq!(direction("claude-opus-5-5", "opus"), Unknown);
        assert_eq!(direction("claude-opus-latest", "claude-opus-4-8"), Unknown);
        assert_eq!(direction("", "claude-opus-4-8"), Unknown);
        // Та же версия под другим именем — не вверх и не вниз.
        assert_eq!(
            direction("claude-opus-5-5-20260101", "claude-opus-5-5"),
            Unknown
        );
    }
}
