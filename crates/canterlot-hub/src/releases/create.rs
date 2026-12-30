use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::{authority, conflict, hidden, invalid, view};
use crate::session_tools::{Caller, ToolContext, ToolError, parse_arguments};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Create {
    project_id: Option<Uuid>,
    idempotency_key: String,
    version: String,
    goal: String,
    #[serde(default)]
    tasks: Vec<Promise>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Promise {
    title: String,
    acceptance: Option<String>,
    task_id: Option<Uuid>,
    revision: Option<i64>,
}

fn line(text: &str) -> Result<String, ToolError> {
    let value: String = text.trim().nfc().collect();
    if value.is_empty() || value.chars().count() > 200 || value.chars().any(char::is_control) {
        return Err(invalid(
            "Expected a single-line version or title (1-200 characters)",
        ));
    }
    Ok(value)
}

fn prose(text: &str, max: usize) -> Result<String, ToolError> {
    let value = text.trim();
    if value.is_empty() || value.len() > max || value.contains('\0') {
        return Err(invalid("Empty, invalid or oversized goal or acceptance"));
    }
    Ok(value.to_owned())
}

impl Create {
    fn validate(&mut self) -> Result<BTreeMap<Uuid, i64>, ToolError> {
        self.version = line(&self.version)?;
        self.goal = prose(&self.goal, 4096)?;
        if self.idempotency_key.trim().is_empty()
            || self.idempotency_key.len() > 256
            || self.tasks.len() > 100
        {
            return Err(invalid(
                "Expected a key of 1-256 bytes and at most 100 tasks",
            ));
        }
        let mut expected = BTreeMap::new();
        for task in &mut self.tasks {
            task.title = line(&task.title)?;
            task.acceptance = task
                .acceptance
                .as_deref()
                .map(|s| prose(s, 2048))
                .transpose()?;
            match (task.task_id, task.revision) {
                (None, None) => (),
                (Some(id), Some(rev)) if rev > 0 && self.project_id.is_some() => {
                    if expected.insert(id, rev).is_some() {
                        return Err(invalid("Duplicate task_id"));
                    }
                }
                _ => {
                    return Err(invalid(
                        "A board link requires project_id, task_id and revision",
                    ));
                }
            }
        }
        Ok(expected)
    }
}

pub(crate) async fn create(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let mut args: Create = parse_arguments("release_create", args)?;
    let expected = args.validate()?;
    let key = Sha256::digest(args.idempotency_key.as_bytes()).to_vec();
    let hash = Sha256::digest(serde_json::to_vec(&args).expect("serializable release")).to_vec();
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, true).await?;
    if args.project_id.is_some() && args.project_id != scope.project {
        return Err(hidden());
    }
    // Допуск и режим перепроверены под блокировкой владельца. При повторе
    // доска уже может быть перенесена: сверяем намерение, а не живые строки.
    let previous: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
        "select id,request_hash from releases
         where owner_id=$1 and memory_domain=$2 and creator_id=$3 and key_hash=$4",
    )
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(caller.conversation_id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    let id = if let Some((id, digest)) = previous {
        if digest != hash {
            return Err(conflict(
                "Idempotency key already used for a different request",
            ));
        }
        id
    } else {
        if !expected.is_empty() {
            lock_tasks(&mut tx, caller, expected).await?;
        }
        let id = Uuid::now_v7();
        sqlx::query("insert into releases(id,owner_id,memory_domain,creator_id,project_id,version,goal,key_hash,request_hash)
                     values($1,$2,$3,$4,$5,$6,$7,$8,$9) on conflict do nothing returning id")
            .bind(id).bind(caller.owner_id).bind(&scope.domain).bind(caller.conversation_id)
            .bind(args.project_id).bind(&args.version).bind(&args.goal).bind(key).bind(hash)
            .fetch_optional(&mut *tx).await?.ok_or_else(||conflict("Release version already reserved"))?;
        for (index, task) in args.tasks.iter().enumerate() {
            if let Some(task_id) = task.task_id {
                // Конфликт проекта не превращаем в перепривязку. Храним
                // первоначальное основание и после передачи доски.
                sqlx::query(
                    "insert into release_task_origins(task_id,project_id,origin_conversation_id)
                             values($1,$2,$3) on conflict do nothing",
                )
                .bind(task_id)
                .bind(args.project_id)
                .bind(caller.conversation_id)
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query("insert into release_members(release_id,position,title,acceptance,task_id,task_revision,project_id,controlling)
                         select $1,$2,$3,$4,$5,$6,$7,$5::uuid is not null
                         where $5 is null or exists(select 1 from release_task_origins where task_id=$5 and project_id=$7)
                         on conflict do nothing returning release_id")
                .bind(id).bind(index as i32).bind(&task.title).bind(&task.acceptance)
                .bind(task.task_id).bind(task.revision).bind(task.task_id.and(args.project_id))
                .fetch_optional(&mut *tx).await?.ok_or_else(||conflict("Task is controlled by another release or project"))?;
        }
        id
    };
    let result = view(&mut tx, caller, &scope, id).await?;
    tx.commit().await?;
    Ok(result)
}

async fn lock_tasks(
    conn: &mut PgConnection,
    caller: &Caller,
    expected: BTreeMap<Uuid, i64>,
) -> Result<(), ToolError> {
    let ids: Vec<_> = expected.keys().copied().collect();
    let rows: Vec<(Uuid,i64)> = sqlx::query_as(
        "select id,revision from plan_tasks where owner_id=$1 and orchestrator_conversation_id=$2
           and id=any($3) and archived_at is null and state in ('waiting','in_progress','in_review','blocked')
         order by number for update",
    )
    .bind(caller.owner_id).bind(caller.conversation_id).bind(ids).fetch_all(conn).await?;
    if rows.len() != expected.len()
        || rows
            .iter()
            .any(|(id, revision)| expected.get(id) != Some(revision))
    {
        return Err(conflict("Expected current open tasks on your own board"));
    }
    Ok(())
}
