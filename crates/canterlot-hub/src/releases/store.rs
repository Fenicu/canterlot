//! Хранилище выпусков: видимость, снимки, история, команды повтора и доказательства.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection};
use uuid::Uuid;

use super::authority::Scope;
use super::model::*;
use crate::events::{self, NewEvent, Scope as EventScope};
use crate::requests::{self, NewRequest, RequestKind, RequestState};
use crate::session_tools::{Caller, ToolError, ToolErrorCode};

#[derive(Debug, Clone, FromRow)]
pub struct ReleaseRow {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub memory_domain: String,
    pub creator_id: Uuid,
    pub project_id: Option<Uuid>,
    pub version: String,
    pub goal: String,
    pub state: String,
    pub revision: i64,
    pub agreed_revision: Option<i64>,
    pub published_build_id: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
pub struct MemberRow {
    pub position: i32,
    pub title: String,
    pub acceptance: Option<String>,
    pub task_id: Option<Uuid>,
    pub task_revision: Option<i64>,
}

#[derive(Debug, Clone, FromRow)]
pub struct HistoryRow {
    pub seq: i64,
    pub kind: String,
    pub revision: i64,
    pub state: String,
    pub actor_kind: String,
    pub actor_conversation_id: Option<Uuid>,
    pub request_id: Option<Uuid>,
    pub payload: Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct EvidenceRow {
    pub id: Uuid,
    pub release_id: Uuid,
    pub project_id: Option<Uuid>,
    pub revision: i64,
    pub kind: String,
    pub source: String,
    pub verified: bool,
    pub member_position: Option<i32>,
    pub build_id: Option<String>,
    pub note: Option<String>,
    pub actor_conversation_id: Option<Uuid>,
    pub recorded_at: DateTime<Utc>,
}

pub enum HistoryWrite {
    Written,
    Full,
    TooLarge,
}

pub fn db_tool(error: sqlx::Error) -> ToolError {
    if let sqlx::Error::Database(db) = &error
        && db.code().as_deref() == Some("23505")
    {
        return conflict("Release version, key or task already exists");
    }
    error.into()
}

pub fn release_state(release: &ReleaseRow) -> Result<ReleaseState, ToolError> {
    ReleaseState::parse(&release.state).ok_or_else(|| ToolError::new(ToolErrorCode::Internal))
}

pub async fn lock_journal(conn: &mut PgConnection, owner_id: Uuid) -> Result<(), ToolError> {
    events::lock_scope(conn, &EventScope::Conversations { owner_id })
        .await
        .map_err(ToolError::from)
}

pub fn key_hash(key: &str) -> Vec<u8> {
    Sha256::digest(key.as_bytes()).to_vec()
}

pub fn create_request_hash<T: Serialize>(args: &T) -> Result<Vec<u8>, ToolError> {
    let bytes = serde_json::to_vec(args).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    Ok(Sha256::digest(bytes).to_vec())
}

pub fn intent_hash<T: Serialize>(operation: &str, args: &T) -> Result<Vec<u8>, ToolError> {
    let mut hasher = Sha256::new();
    hasher.update(operation.as_bytes());
    hasher.update([0]);
    hasher.update(serde_json::to_vec(args).map_err(|_| ToolError::new(ToolErrorCode::Internal))?);
    Ok(hasher.finalize().to_vec())
}

pub async fn lookup_command(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    key: &[u8],
    hash: &[u8],
    create: bool,
) -> Result<Option<Value>, ToolError> {
    let row: Option<(Vec<u8>, Value)> = sqlx::query_as(
        "select request_hash,result from release_commands
         where owner_id=$1 and memory_domain=$2 and conversation_id=$3 and key_hash=$4",
    )
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(caller.conversation_id)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((stored, result)) = row {
        if stored != hash {
            return Err(conflict(
                "Idempotency key already used for a different request",
            ));
        }
        return Ok(Some(result));
    }
    if !create {
        let legacy: bool = sqlx::query_scalar(
            "select exists(select 1 from releases
             where owner_id=$1 and memory_domain=$2 and creator_id=$3 and key_hash=$4)",
        )
        .bind(caller.owner_id)
        .bind(&scope.domain)
        .bind(caller.conversation_id)
        .bind(key)
        .fetch_one(&mut *conn)
        .await?;
        if legacy {
            return Err(conflict(
                "Idempotency key already used for a different request",
            ));
        }
    }
    Ok(None)
}

pub async fn store_command(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    key: &[u8],
    hash: &[u8],
    operation: &str,
    result: &Value,
) -> Result<(), ToolError> {
    let bytes = serde_json::to_vec(result).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    if bytes.len() > 131072 {
        return Err(conflict("Release outcome is too large"));
    }
    sqlx::query(
        "insert into release_commands
         (owner_id,memory_domain,conversation_id,key_hash,operation,request_hash,result)
         values($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(caller.owner_id)
    .bind(&scope.domain)
    .bind(caller.conversation_id)
    .bind(key)
    .bind(operation)
    .bind(hash)
    .bind(result)
    .execute(&mut *conn)
    .await
    .map_err(db_tool)?;
    Ok(())
}

pub async fn load_release(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    id: Uuid,
    lock: bool,
) -> Result<ReleaseRow, ToolError> {
    let sql = if lock {
        "select r.* from releases r
         where r.id=$5 and r.owner_id=$1 and r.memory_domain=$2
           and (r.project_id=$3 or (r.project_id is null and r.creator_id=$4))
         for update"
    } else {
        "select r.* from releases r
         where r.id=$5 and r.owner_id=$1 and r.memory_domain=$2
           and (r.project_id=$3 or (r.project_id is null and r.creator_id=$4))"
    };
    sqlx::query_as::<_, ReleaseRow>(sql)
        .bind(caller.owner_id)
        .bind(&scope.domain)
        .bind(scope.project)
        .bind(caller.conversation_id)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(hidden)
}

pub async fn load_release_owned(
    conn: &mut PgConnection,
    owner_id: Uuid,
    id: Uuid,
    lock: bool,
) -> Result<Option<ReleaseRow>, sqlx::Error> {
    let sql = if lock {
        "select r.* from releases r where r.id=$1 and r.owner_id=$2 for update"
    } else {
        "select r.* from releases r where r.id=$1 and r.owner_id=$2"
    };
    sqlx::query_as::<_, ReleaseRow>(sql)
        .bind(id)
        .bind(owner_id)
        .fetch_optional(&mut *conn)
        .await
}

pub async fn load_members(
    conn: &mut PgConnection,
    release_id: Uuid,
) -> Result<Vec<MemberRow>, sqlx::Error> {
    sqlx::query_as::<_, MemberRow>(
        "select position,title,acceptance,task_id,task_revision
         from release_members where release_id=$1 order by position",
    )
    .bind(release_id)
    .fetch_all(&mut *conn)
    .await
}

pub fn snapshot_from(release: &ReleaseRow, members: &[MemberRow]) -> PromiseSnapshot {
    PromiseSnapshot {
        version: release.version.clone(),
        goal: release.goal.clone(),
        tasks: members
            .iter()
            .map(|member| MemberSnapshot {
                title: member.title.clone(),
                acceptance: member.acceptance.clone(),
                task_id: member.task_id,
                revision: member.task_revision,
            })
            .collect(),
    }
}

pub async fn load_snapshot(
    conn: &mut PgConnection,
    release: &ReleaseRow,
) -> Result<(PromiseSnapshot, Vec<MemberRow>), ToolError> {
    let members = load_members(&mut *conn, release.id).await?;
    Ok((snapshot_from(release, &members), members))
}

pub fn history_json(row: &HistoryRow) -> Value {
    json!({
        "seq": row.seq,
        "kind": row.kind,
        "revision": row.revision,
        "state": row.state,
        "actor": row.actor_kind,
        "origin_conversation_id": row.actor_conversation_id,
        "request_id": row.request_id,
        "payload": row.payload,
        "created_at": crate::conversations::time(row.created_at),
    })
}

pub fn evidence_json(row: &EvidenceRow) -> Value {
    json!({
        "id": row.id,
        "kind": row.kind,
        "source": row.source,
        "verified": row.verified,
        "project_id": row.project_id,
        "release_id": row.release_id,
        "revision": row.revision,
        "member_position": row.member_position,
        "build_id": row.build_id,
        "note": row.note,
        "origin_conversation_id": row.actor_conversation_id,
        "recorded_at": crate::conversations::time(row.recorded_at),
    })
}

pub async fn latest_publication(
    conn: &mut PgConnection,
    release_id: Uuid,
    revision: i64,
    project_id: Option<Uuid>,
    build_id: Option<&str>,
) -> Result<Option<EvidenceRow>, sqlx::Error> {
    sqlx::query_as::<_, EvidenceRow>(
        "select id,release_id,project_id,revision,kind,source,verified,member_position,
                build_id,note,actor_conversation_id,recorded_at
         from release_evidence
         where release_id=$1 and revision=$2 and project_id is not distinct from $3
           and kind='publication' and ($4::text is null or build_id=$4)
         order by (source='trusted') desc, recorded_at desc, id desc limit 1",
    )
    .bind(release_id)
    .bind(revision)
    .bind(project_id)
    .bind(build_id)
    .fetch_optional(&mut *conn)
    .await
}

pub async fn view_detail(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    release_id: Uuid,
    limit: i64,
) -> Result<Value, ToolError> {
    view_detail_with(conn, caller, scope, release_id, limit, false).await
}

pub async fn view_detail_locked(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    release_id: Uuid,
    limit: i64,
) -> Result<Value, ToolError> {
    view_detail_with(conn, caller, scope, release_id, limit, true).await
}

async fn view_detail_with(
    conn: &mut PgConnection,
    caller: &Caller,
    scope: &Scope,
    release_id: Uuid,
    limit: i64,
    locked: bool,
) -> Result<Value, ToolError> {
    let release = load_release(&mut *conn, caller, scope, release_id, locked).await?;
    let members = load_members(&mut *conn, release_id).await?;
    let tasks = serde_json::to_value(snapshot_from(&release, &members).tasks)
        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    let mut rows: Vec<HistoryRow> = sqlx::query_as(
        "select seq,kind,revision,state,actor_kind,actor_conversation_id,request_id,payload,created_at
         from release_history where release_id=$1 order by seq desc limit $2",
    )
    .bind(release_id)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let mut selected = Vec::new();
    let mut bytes = 0usize;
    for row in rows.drain(..) {
        let value = history_json(&row);
        let len = serde_json::to_vec(&value)
            .map_err(|_| ToolError::new(ToolErrorCode::Internal))?
            .len();
        if !selected.is_empty() && bytes + len > MAX_HISTORY_BYTES {
            break;
        }
        bytes += len;
        selected.push(value);
    }
    selected.reverse();
    let publication = match release.published_build_id.as_deref() {
        Some(build_id) => latest_publication(
            &mut *conn,
            release_id,
            release.revision,
            release.project_id,
            Some(build_id),
        )
        .await?
        .map(|row| evidence_json(&row))
        .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let state = release_state(&release)?;
    Ok(json!({
        "id": release.id,
        "project_id": release.project_id,
        "version": release.version,
        "goal": release.goal,
        "state": state.as_str(),
        "revision": release.revision,
        "agreed_revision": release.agreed_revision,
        "tasks": tasks,
        "publication": publication,
        "history": selected,
    }))
}

#[allow(clippy::too_many_arguments)]
pub async fn append_history(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    kind: &str,
    revision: i64,
    state: ReleaseState,
    actor_kind: &str,
    actor_conversation_id: Option<Uuid>,
    request_id: Option<Uuid>,
    payload: Value,
    limit: i64,
) -> Result<HistoryWrite, sqlx::Error> {
    let next: i64 = sqlx::query_scalar(
        "select coalesce(max(seq),0)+1 from release_history where release_id=$1",
    )
    .bind(release.id)
    .fetch_one(&mut *conn)
    .await?;
    if next > limit {
        return Ok(HistoryWrite::Full);
    }
    let bytes = match serde_json::to_vec(&payload) {
        Ok(value) => value,
        Err(_) => return Ok(HistoryWrite::TooLarge),
    };
    if bytes.len() > 65536 {
        return Ok(HistoryWrite::TooLarge);
    }
    sqlx::query(
        "insert into release_history
         (release_id,seq,owner_id,memory_domain,project_id,kind,revision,state,
          actor_kind,actor_conversation_id,request_id,payload)
         values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
    )
    .bind(release.id)
    .bind(next)
    .bind(release.owner_id)
    .bind(&release.memory_domain)
    .bind(release.project_id)
    .bind(kind)
    .bind(revision)
    .bind(state.as_str())
    .bind(actor_kind)
    .bind(actor_conversation_id)
    .bind(request_id)
    .bind(payload)
    .execute(&mut *conn)
    .await?;
    Ok(HistoryWrite::Written)
}

#[allow(clippy::too_many_arguments)]
async fn require_history_with_limit(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    kind: &str,
    revision: i64,
    state: ReleaseState,
    actor_kind: &str,
    actor_conversation_id: Option<Uuid>,
    request_id: Option<Uuid>,
    payload: Value,
    limit: i64,
) -> Result<(), ToolError> {
    match append_history(
        conn,
        release,
        kind,
        revision,
        state,
        actor_kind,
        actor_conversation_id,
        request_id,
        payload,
        limit,
    )
    .await?
    {
        HistoryWrite::Written => Ok(()),
        HistoryWrite::Full => Err(conflict("Release history is full")),
        HistoryWrite::TooLarge => Err(conflict("Release history entry is too large")),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn require_history(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    kind: &str,
    revision: i64,
    state: ReleaseState,
    actor_kind: &str,
    actor_conversation_id: Option<Uuid>,
    request_id: Option<Uuid>,
    payload: Value,
) -> Result<(), ToolError> {
    require_history_with_limit(
        conn,
        release,
        kind,
        revision,
        state,
        actor_kind,
        actor_conversation_id,
        request_id,
        payload,
        MAX_HISTORY,
    )
    .await
}

/// Терминальные переходы и решения по уже открытым карточкам помещаются в
/// ограниченный запас, чтобы не остаться без записи истории.
#[allow(clippy::too_many_arguments)]
pub async fn require_final_history(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    kind: &str,
    revision: i64,
    state: ReleaseState,
    actor_kind: &str,
    actor_conversation_id: Option<Uuid>,
    request_id: Option<Uuid>,
    payload: Value,
) -> Result<(), ToolError> {
    require_history_with_limit(
        conn,
        release,
        kind,
        revision,
        state,
        actor_kind,
        actor_conversation_id,
        request_id,
        payload,
        MAX_FINAL_HISTORY,
    )
    .await
}

pub async fn lock_tasks_owned_board(
    conn: &mut PgConnection,
    caller: &Caller,
    expected: &BTreeMap<Uuid, i64>,
) -> Result<(), ToolError> {
    if expected.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = expected.keys().copied().collect();
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(
        "select id,revision from plan_tasks where owner_id=$1 and orchestrator_conversation_id=$2
           and id=any($3) and archived_at is null and state in ('waiting','in_progress','in_review','blocked')
         order by number for update",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() != expected.len()
        || rows
            .iter()
            .any(|(id, revision)| expected.get(id) != Some(revision))
    {
        return Err(conflict("Expected current open tasks on your own board"));
    }
    Ok(())
}

pub async fn ensure_origins(
    conn: &mut PgConnection,
    caller: &Caller,
    project_id: Option<Uuid>,
    snapshot: &PromiseSnapshot,
) -> Result<(), ToolError> {
    for member in &snapshot.tasks {
        let Some(task_id) = member.task_id else {
            continue;
        };
        let Some(project_id) = project_id else {
            return Err(invalid(
                "A board link requires project_id, task_id and revision",
            ));
        };
        let origin: Option<Uuid> =
            sqlx::query_scalar("select project_id from release_task_origins where task_id=$1")
                .bind(task_id)
                .fetch_optional(&mut *conn)
                .await?;
        match origin {
            Some(existing) if existing != project_id => {
                return Err(conflict("Task belongs to another project"));
            }
            Some(_) => {}
            None => {
                sqlx::query(
                    "insert into release_task_origins(task_id,project_id,origin_conversation_id)
                     values($1,$2,$3)",
                )
                .bind(task_id)
                .bind(project_id)
                .bind(caller.conversation_id)
                .execute(&mut *conn)
                .await
                .map_err(db_tool)?;
            }
        }
    }
    Ok(())
}

pub async fn check_origins(
    conn: &mut PgConnection,
    project_id: Option<Uuid>,
    snapshot: &PromiseSnapshot,
) -> Result<(), ToolError> {
    for member in &snapshot.tasks {
        let Some(task_id) = member.task_id else {
            continue;
        };
        let Some(project_id) = project_id else {
            return Err(invalid(
                "A board link requires project_id, task_id and revision",
            ));
        };
        let origin: Option<Uuid> =
            sqlx::query_scalar("select project_id from release_task_origins where task_id=$1")
                .bind(task_id)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(existing) = origin
            && existing != project_id
        {
            return Err(conflict("Task belongs to another project"));
        }
    }
    Ok(())
}

pub async fn replace_members(
    conn: &mut PgConnection,
    release_id: Uuid,
    project_id: Option<Uuid>,
    snapshot: &PromiseSnapshot,
) -> Result<(), ToolError> {
    sqlx::query("delete from release_members where release_id=$1")
        .bind(release_id)
        .execute(&mut *conn)
        .await?;
    for (position, member) in snapshot.tasks.iter().enumerate() {
        let member_project = if member.task_id.is_some() {
            project_id
        } else {
            None
        };
        let inserted: Option<Uuid> = sqlx::query_scalar(
            "insert into release_members
             (release_id,position,title,acceptance,task_id,task_revision,project_id,controlling)
             values($1,$2,$3,$4,$5,$6,$7,$5::uuid is not null)
             on conflict do nothing returning release_id",
        )
        .bind(release_id)
        .bind(position as i32)
        .bind(&member.title)
        .bind(&member.acceptance)
        .bind(member.task_id)
        .bind(member.revision)
        .bind(member_project)
        .fetch_optional(&mut *conn)
        .await?;
        if inserted.is_none() {
            return Err(conflict(
                "Task is controlled by another release or belongs to another project",
            ));
        }
    }
    Ok(())
}

pub async fn save_revision(
    conn: &mut PgConnection,
    release_id: Uuid,
    revision: i64,
    snapshot: &PromiseSnapshot,
) -> Result<(), ToolError> {
    let members = serde_json::to_value(&snapshot.tasks)
        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    sqlx::query(
        "insert into release_revisions(release_id,revision,version,goal,members)
         values($1,$2,$3,$4,$5)",
    )
    .bind(release_id)
    .bind(revision)
    .bind(&snapshot.version)
    .bind(&snapshot.goal)
    .bind(members)
    .execute(&mut *conn)
    .await
    .map_err(db_tool)?;
    Ok(())
}

pub async fn find_execution(
    conn: &mut PgConnection,
    caller: &Caller,
) -> Result<(Uuid, i64), ToolError> {
    let live: Option<(Uuid, i64)> = sqlx::query_as(
        "select id,generation from executions
         where id=$1 and conversation_id=$2 and state not in ('stopped','failed','owner_lost')",
    )
    .bind(caller.execution_id)
    .bind(caller.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(row) = live {
        return Ok(row);
    }
    let latest: Option<(Uuid, i64)> = sqlx::query_as(
        "select id,generation from executions
         where conversation_id=$1 and state not in ('stopped','failed','owner_lost')
         order by generation desc limit 1",
    )
    .bind(caller.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    latest.ok_or_else(|| ToolError::new(ToolErrorCode::ConversationClosed))
}

#[allow(clippy::too_many_arguments)]
pub async fn open_release_request(
    conn: &mut PgConnection,
    caller: &Caller,
    release: &ReleaseRow,
    operation: ProposalOperation,
    before: Option<PromiseSnapshot>,
    after: PromiseSnapshot,
    reason: String,
    correlation_id: Uuid,
) -> Result<Uuid, ToolError> {
    let waiting: bool = sqlx::query_scalar(
        "select exists(select 1 from requests
         where kind='release_change' and state in ('open','decision_saved')
           and request_payload->>'release_id'=$1)",
    )
    .bind(release.id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    if waiting {
        return Err(conflict("A release decision is already waiting"));
    }
    let (execution_id, generation) = find_execution(&mut *conn, caller).await?;
    let diff = diff_payload(before.as_ref(), &after);
    let content_hash = proposal_hash(operation, release.revision, before.as_ref(), &after)?;
    let proposal = ReleaseProposal {
        release_id: release.id,
        operation,
        base_revision: release.revision,
        reason,
        before,
        after,
        diff,
        content_hash,
    };
    let payload =
        serde_json::to_value(&proposal).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    let id = Uuid::now_v7();
    requests::create_request_in_tx(
        &mut *conn,
        &NewRequest {
            id,
            conversation_id: caller.conversation_id,
            execution_id,
            generation,
            kind: RequestKind::ReleaseChange,
            native_request_id: format!("release:{}:{}", release.id, id),
            request_payload: payload.clone(),
            expires_at: None,
        },
    )
    .await?;
    let event = events::append(
        &mut *conn,
        NewEvent {
            scope: EventScope::Conversation {
                id: caller.conversation_id,
            },
            kind: "request_opened",
            conversation_id: Some(caller.conversation_id),
            execution_id: Some(execution_id),
            payload: json!({
                "request_id": id,
                "kind": RequestKind::ReleaseChange.as_str(),
                "payload": payload,
            }),
            correlation_id,
        },
    )
    .await?;
    sqlx::query("update requests set created_seq=$2 where id=$1")
        .bind(id)
        .bind(event.scope_seq)
        .execute(&mut *conn)
        .await?;
    crate::notify::on_request_opened_in_tx(&mut *conn, caller.conversation_id, id).await?;
    Ok(id)
}

pub async fn close_open_release_requests(
    conn: &mut PgConnection,
    release_id: Uuid,
    reason: &str,
    correlation_id: Uuid,
) -> Result<(), ToolError> {
    let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "select id,conversation_id,execution_id from requests
         where kind='release_change' and state='open' and request_payload->>'release_id'=$1
         order by id for update",
    )
    .bind(release_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    for (id, conversation_id, execution_id) in rows {
        sqlx::query(
            "update requests set state='closed_without_decision', updated_at=clock_timestamp()
             where id=$1",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
        events::append(
            &mut *conn,
            NewEvent {
                scope: EventScope::Conversation {
                    id: conversation_id,
                },
                kind: "request_closed",
                conversation_id: Some(conversation_id),
                execution_id: Some(execution_id),
                payload: json!({"request_id": id, "reason": reason}),
                correlation_id,
            },
        )
        .await?;
    }
    Ok(())
}

pub async fn close_request_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    request_id: Uuid,
    expected: RequestState,
    next: RequestState,
    reason: &str,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(conversation_id)
        .execute(&mut *conn)
        .await?;
    let row: Option<(RequestState, Uuid)> = sqlx::query_as(
        "select state,execution_id from requests
         where id=$1 and conversation_id=$2 and kind='release_change' for update",
    )
    .bind(request_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, execution_id)) = row.filter(|(state, _)| *state == expected) else {
        return Ok(false);
    };
    sqlx::query("update requests set state=$2, updated_at=clock_timestamp() where id=$1")
        .bind(request_id)
        .bind(next.as_str())
        .execute(&mut *conn)
        .await?;
    events::append(
        &mut *conn,
        NewEvent {
            scope: EventScope::Conversation {
                id: conversation_id,
            },
            kind: "request_closed",
            conversation_id: Some(conversation_id),
            execution_id: Some(execution_id),
            payload: json!({"request_id": request_id, "reason": reason}),
            correlation_id,
        },
    )
    .await?;
    Ok(true)
}

#[derive(FromRow)]
struct ConversationAuthority {
    memory_domain: Option<String>,
    permission_mode: Option<String>,
    pending_settings: Option<Value>,
    spawn_depth: i32,
    side_of: Option<Uuid>,
    trashed_at: Option<DateTime<Utc>>,
    archived_at: Option<DateTime<Utc>>,
    machine_id: Uuid,
    workdir: Option<String>,
}

/// Перепроверка допуска разговора к выпуску под замками решения владельца.
pub async fn conversation_has_authority(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<ConversationAuthority> = sqlx::query_as(
        "select memory_domain,permission_mode,pending_settings,spawn_depth,side_of,
                trashed_at,archived_at,machine_id,workdir
         from conversations where id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    if row.memory_domain.as_deref() != Some(release.memory_domain.as_str())
        || row.permission_mode.as_deref() == Some("read_only")
        || row
            .pending_settings
            .as_ref()
            .and_then(|value| value.get("permission_mode"))
            .and_then(Value::as_str)
            == Some("read_only")
        || row.spawn_depth != 0
        || row.side_of.is_some()
        || row.trashed_at.is_some()
        || row.archived_at.is_some()
    {
        return Ok(false);
    }
    let Some(project_id) = release.project_id else {
        return Ok(release.creator_id == conversation_id);
    };
    let binding: bool = sqlx::query_scalar(
        "select exists(select 1 from release_bindings b
         join release_projects p on p.id=b.project_id
         where b.conversation_id=$1 and b.project_id=$2 and b.revoked_at is null
           and b.machine_id=$3 and b.workdir=$4
           and p.owner_id=$5 and p.memory_domain=$6)",
    )
    .bind(conversation_id)
    .bind(project_id)
    .bind(row.machine_id)
    .bind(row.workdir.unwrap_or_default())
    .bind(owner_id)
    .bind(&release.memory_domain)
    .fetch_one(&mut *conn)
    .await?;
    Ok(binding)
}

pub async fn compute_readiness(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    members: &[MemberRow],
) -> Result<Value, ToolError> {
    let task_ids: Vec<Uuid> = members.iter().filter_map(|member| member.task_id).collect();
    let task_states: HashMap<Uuid, String> = if task_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, String)>(
            "select id,state from plan_tasks where owner_id=$1 and id=any($2)",
        )
        .bind(release.owner_id)
        .bind(task_ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect()
    };
    let evidence_rows: Vec<(i32, Option<String>, DateTime<Utc>)> = sqlx::query_as(
        "select member_position,note,recorded_at from release_evidence
         where release_id=$1 and revision=$2 and kind='readiness' and source='manual'
           and member_position is not null
         order by recorded_at desc, id desc",
    )
    .bind(release.id)
    .bind(release.revision)
    .fetch_all(&mut *conn)
    .await?;
    let mut manual: HashMap<i32, (Option<String>, DateTime<Utc>)> = HashMap::new();
    for (position, note, recorded_at) in evidence_rows {
        manual.entry(position).or_insert((note, recorded_at));
    }
    let mut members_view = Vec::with_capacity(members.len());
    let mut reasons = Vec::new();
    let mut satisfied = 0i64;
    let mut missing = 0i64;
    let mut blocked = 0i64;
    let mut pending = 0i64;
    let mut manual_count = 0i64;
    for member in members {
        let (status, code, source, task_state, evidence) = if let Some(task_id) = member.task_id {
            match task_states.get(&task_id) {
                None => (
                    "missing".to_owned(),
                    "task_missing".to_owned(),
                    json!("plan_task"),
                    Value::Null,
                    Value::Null,
                ),
                Some(state) if state == "done" => (
                    "satisfied".to_owned(),
                    "task_done".to_owned(),
                    json!("plan_task"),
                    json!(state),
                    Value::Null,
                ),
                Some(state) if state == "blocked" => (
                    "blocked".to_owned(),
                    "task_blocked".to_owned(),
                    json!("plan_task"),
                    json!(state),
                    Value::Null,
                ),
                Some(state) if state == "cancelled" => (
                    "missing".to_owned(),
                    "task_cancelled".to_owned(),
                    json!("plan_task"),
                    json!(state),
                    Value::Null,
                ),
                Some(state) => (
                    "pending".to_owned(),
                    format!("task_{state}"),
                    json!("plan_task"),
                    json!(state),
                    Value::Null,
                ),
            }
        } else if let Some((note, recorded_at)) = manual.get(&member.position) {
            (
                "satisfied".to_owned(),
                "manual_evidence".to_owned(),
                json!("manual"),
                Value::Null,
                json!({
                    "source": "manual",
                    "verified": false,
                    "note": note,
                    "recorded_at": crate::conversations::time(*recorded_at),
                }),
            )
        } else {
            (
                "missing".to_owned(),
                "manual_evidence_missing".to_owned(),
                json!("manual"),
                Value::Null,
                Value::Null,
            )
        };
        match status.as_str() {
            "satisfied" => satisfied += 1,
            "blocked" => blocked += 1,
            "pending" => pending += 1,
            _ => missing += 1,
        }
        if code == "manual_evidence" {
            manual_count += 1;
        }
        if status != "satisfied" {
            reasons.push(json!({
                "code": code,
                "member_position": member.position,
                "status": status,
            }));
        }
        members_view.push(json!({
            "position": member.position,
            "title": member.title,
            "task_id": member.task_id,
            "status": status,
            "code": code,
            "source": source,
            "task_state": task_state,
            "evidence": evidence,
        }));
    }
    if members.is_empty() {
        reasons.push(json!({
            "code": "no_members",
            "member_position": null,
            "status": "missing",
        }));
    }
    let ready = !members.is_empty() && satisfied == members.len() as i64;
    Ok(json!({
        "release_id": release.id,
        "project_id": release.project_id,
        "revision": release.revision,
        "state": release_state(release)?.as_str(),
        "ready": ready,
        "deploy_allowed": false,
        "counts": {
            "members": members.len(),
            "satisfied": satisfied,
            "missing": missing,
            "blocked": blocked,
            "pending": pending,
            "manual_evidence": manual_count,
        },
        "members": members_view,
        "reasons": reasons,
    }))
}
