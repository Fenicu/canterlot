//! Создание черновика выпуска: снимок обещания, история и идемпотентный повтор.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::authority;
use super::model::{self, MemberInput, MemberSnapshot, ReleaseState};
use super::store::{self, ReleaseRow};
use super::{conflict, hidden};
use crate::session_tools::{Caller, ToolContext, ToolError, parse_arguments};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Create {
    project_id: Option<Uuid>,
    idempotency_key: String,
    version: String,
    goal: String,
    #[serde(default)]
    tasks: Vec<MemberInput>,
}

pub(crate) async fn create(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let mut args: Create = parse_arguments("release_create", args)?;
    model::validate_key(&args.idempotency_key)?;
    if args.tasks.len() > model::MAX_MEMBERS {
        return Err(model::invalid("At most 100 tasks"));
    }
    let snapshot = model::build_snapshot(args.project_id, &args.version, &args.goal, &args.tasks)?;
    let expected: BTreeMap<Uuid, i64> = snapshot
        .tasks
        .iter()
        .filter_map(|member| member.task_id.zip(member.revision))
        .collect();
    // Нормализованный запрос даёт тот же отпечаток, что у прежних черновиков.
    args.version = snapshot.version.clone();
    args.goal = snapshot.goal.clone();
    args.tasks = snapshot
        .tasks
        .iter()
        .map(|member: &MemberSnapshot| MemberInput {
            title: member.title.clone(),
            acceptance: member.acceptance.clone(),
            task_id: member.task_id,
            revision: member.revision,
        })
        .collect();
    let key = store::key_hash(&args.idempotency_key);
    let hash = store::create_request_hash(&args)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, true).await?;
    if args.project_id.is_some() && args.project_id != scope.project {
        return Err(hidden());
    }
    if let Some(result) = store::lookup_command(&mut tx, caller, &scope, &key, &hash, true).await? {
        tx.commit().await?;
        return Ok(result);
    }
    let legacy: Option<(Uuid, Vec<u8>)> = sqlx::query_as(
        "select id,request_hash from releases
         where owner_id=$1 and memory_domain=$2 and creator_id=$3 and key_hash=$4",
    )
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(caller.conversation_id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((id, stored)) = legacy {
        if stored != hash {
            return Err(conflict(
                "Idempotency key already used for a different request",
            ));
        }
        let result =
            store::view_detail(&mut tx, caller, &scope, id, model::DEFAULT_HISTORY_LIMIT).await?;
        store::store_command(
            &mut tx,
            caller,
            &scope,
            &key,
            &hash,
            "release.create",
            &result,
        )
        .await?;
        tx.commit().await?;
        return Ok(result);
    }
    store::lock_journal(&mut tx, caller.owner_id).await?;
    store::lock_tasks_owned_board(&mut tx, caller, &expected).await?;
    let id = Uuid::now_v7();
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "insert into releases
         (id,owner_id,memory_domain,creator_id,project_id,version,goal,key_hash,request_hash,
          state,revision,agreed_revision)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,'draft',1,null)
         on conflict do nothing returning id",
    )
    .bind(id)
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(caller.conversation_id)
    .bind(args.project_id)
    .bind(&snapshot.version)
    .bind(&snapshot.goal)
    .bind(&key)
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    if inserted.is_none() {
        return Err(conflict("Release version already reserved"));
    }
    store::ensure_origins(&mut tx, caller, args.project_id, &snapshot).await?;
    store::replace_members(&mut tx, id, args.project_id, &snapshot).await?;
    store::save_revision(&mut tx, id, 1, &snapshot).await?;
    let release: ReleaseRow = sqlx::query_as("select r.* from releases r where r.id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    store::require_history(
        &mut tx,
        &release,
        "created",
        1,
        ReleaseState::Draft,
        "agent",
        Some(caller.conversation_id),
        None,
        json!({"snapshot": snapshot}),
    )
    .await?;
    let result =
        store::view_detail_locked(&mut tx, caller, &scope, id, model::DEFAULT_HISTORY_LIMIT)
            .await?;
    store::store_command(
        &mut tx,
        caller,
        &scope,
        &key,
        &hash,
        "release.create",
        &result,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}
