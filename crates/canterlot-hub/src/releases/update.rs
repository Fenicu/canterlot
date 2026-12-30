//! Изменение обещания, этапы, свидетельства, решение владельца и готовность выпуска.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use super::authority;
use super::model::*;
use super::store::{
    self, EvidenceRow, ReleaseRow, append_history, check_origins, close_open_release_requests,
    close_request_in_tx, compute_readiness, ensure_origins, key_hash, latest_publication,
    load_members, load_release, load_release_owned, lock_journal, lock_tasks_owned_board,
    open_release_request, replace_members, require_final_history, require_history, save_revision,
    snapshot_from, store_command, view_detail_locked,
};
use crate::crunch::JobOutcome;
use crate::delivery::SubmitError;
use crate::events::{self, Scope as EventScope};
use crate::requests::RequestState;
use crate::scheduler::ClaimedJob;
use crate::session_tools::{Caller, ToolContext, ToolError, origin, subs};

const HINT_PENDING: &str = "The owner decides in the app; wait for the outcome message.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArgs {
    idempotency_key: String,
    release_id: Uuid,
    base_revision: i64,
    version: Option<String>,
    goal: Option<String>,
    tasks: Option<Vec<MemberInput>>,
    reason: Option<String>,
}

#[derive(Serialize)]
struct UpdateIntent {
    release_id: Uuid,
    base_revision: i64,
    version: Option<String>,
    goal: Option<String>,
    tasks: Option<Vec<MemberSnapshot>>,
    reason: String,
}

pub(crate) async fn update(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: UpdateArgs = crate::session_tools::parse_arguments("release_update", args)?;
    validate_key(&args.idempotency_key)?;
    if args.base_revision <= 0 {
        return Err(invalid("base_revision must be positive"));
    }
    let version = args.version.as_deref().map(normalize_line).transpose()?;
    let goal = args
        .goal
        .as_deref()
        .map(|text| normalize_prose(text, 4096))
        .transpose()?;
    let tasks = args
        .tasks
        .as_ref()
        .map(|list| {
            if list.len() > MAX_MEMBERS {
                return Err(invalid("At most 100 tasks"));
            }
            list.iter()
                .map(normalize_member)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let reason = normalize_reason(args.reason.as_deref())?;
    if version.is_none() && goal.is_none() && tasks.is_none() {
        return Err(invalid("Nothing to update: pass version, goal or tasks"));
    }
    let intent = UpdateIntent {
        release_id: args.release_id,
        base_revision: args.base_revision,
        version: version.clone(),
        goal: goal.clone(),
        tasks: tasks.clone(),
        reason: reason.clone(),
    };
    let key = key_hash(&args.idempotency_key);
    let hash = store::intent_hash("release.update", &intent)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, true).await?;
    load_release(&mut tx, caller, &scope, args.release_id, false).await?;
    if let Some(result) = store::lookup_command(&mut tx, caller, &scope, &key, &hash, false).await?
    {
        tx.commit().await?;
        return Ok(result);
    }
    lock_journal(&mut tx, caller.owner_id).await?;
    let release = load_release(&mut tx, caller, &scope, args.release_id, true).await?;
    let state = store::release_state(&release)?;
    if !state.allows_promise_change() {
        return Err(conflict(format!(
            "Release cannot change the promise in state {}",
            state.as_str()
        )));
    }
    if release.revision != args.base_revision {
        return Err(conflict("Release changed; read release_get again"));
    }
    let (before, members) = store::load_snapshot(&mut tx, &release).await?;
    let new_version = version.clone().unwrap_or_else(|| before.version.clone());
    let new_goal = goal.clone().unwrap_or_else(|| before.goal.clone());
    let new_tasks = match &tasks {
        Some(list) => {
            let mut seen = BTreeSet::new();
            for member in list {
                match (member.task_id, member.revision) {
                    (None, None) => (),
                    (Some(id), Some(rev)) if rev > 0 && release.project_id.is_some() => {
                        if !seen.insert(id) {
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
            list.clone()
        }
        None => before.tasks.clone(),
    };
    let after = PromiseSnapshot {
        version: new_version,
        goal: new_goal,
        tasks: new_tasks,
    };
    check_snapshot_size(&after)?;
    if after == before {
        let result =
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?;
        store_command(
            &mut tx,
            caller,
            &scope,
            &key,
            &hash,
            "release.update",
            &result,
        )
        .await?;
        tx.commit().await?;
        return Ok(result);
    }
    if let Some(list) = &tasks {
        let existing: HashMap<Uuid, i64> = members
            .iter()
            .filter_map(|member| member.task_id.zip(member.task_revision))
            .collect();
        let mut expected = BTreeMap::new();
        for member in list {
            if let Some(task_id) = member.task_id {
                let revision = member.revision.unwrap_or_default();
                if existing.get(&task_id) == Some(&revision) {
                    continue;
                }
                expected.insert(task_id, revision);
            }
        }
        lock_tasks_owned_board(&mut tx, caller, &expected).await?;
        if state == ReleaseState::Draft {
            ensure_origins(&mut tx, caller, release.project_id, &after).await?;
        } else {
            check_origins(&mut tx, release.project_id, &after).await?;
        }
    }
    if state == ReleaseState::Draft {
        let new_revision: i64 = sqlx::query_scalar(
            "update releases set version=$2, goal=$3, revision=revision+1,
               published_build_id=null, updated_at=clock_timestamp()
             where id=$1 returning revision",
        )
        .bind(release.id)
        .bind(&after.version)
        .bind(&after.goal)
        .fetch_one(&mut *tx)
        .await
        .map_err(store::db_tool)?;
        if tasks.is_some() {
            replace_members(&mut tx, release.id, release.project_id, &after).await?;
        }
        save_revision(&mut tx, release.id, new_revision, &after).await?;
        require_history(
            &mut tx,
            &release,
            "edited",
            new_revision,
            ReleaseState::Draft,
            "agent",
            Some(caller.conversation_id),
            None,
            json!({"before_revision": release.revision, "snapshot": after}),
        )
        .await?;
        close_open_release_requests(&mut tx, release.id, "superseded", caller.call_id).await?;
        let result =
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?;
        store_command(
            &mut tx,
            caller,
            &scope,
            &key,
            &hash,
            "release.update",
            &result,
        )
        .await?;
        tx.commit().await?;
        return Ok(result);
    }
    let after_version = after.version.clone();
    let request = open_release_request(
        &mut tx,
        caller,
        &release,
        ProposalOperation::Change,
        Some(before),
        after,
        reason,
        caller.call_id,
    )
    .await?;
    require_history(
        &mut tx,
        &release,
        "change_proposed",
        release.revision,
        state,
        "agent",
        Some(caller.conversation_id),
        Some(request),
        json!({
            "operation": "change",
            "base_revision": release.revision,
            "after_version": after_version,
        }),
    )
    .await?;
    let result = json!({
        "status": "pending_approval",
        "release_id": release.id,
        "request_id": request,
        "base_revision": release.revision,
        "hint": HINT_PENDING,
    });
    store_command(
        &mut tx,
        caller,
        &scope,
        &key,
        &hash,
        "release.update",
        &result,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageArgs {
    idempotency_key: String,
    release_id: Uuid,
    base_revision: i64,
    stage: String,
    build_id: Option<String>,
    reason: Option<String>,
}

#[derive(Serialize)]
struct StageIntent<'a> {
    release_id: Uuid,
    base_revision: i64,
    stage: &'a str,
    build_id: Option<String>,
    reason: String,
}

pub(crate) async fn stage(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: StageArgs = crate::session_tools::parse_arguments("release_stage", args)?;
    validate_key(&args.idempotency_key)?;
    if args.base_revision <= 0 {
        return Err(invalid("base_revision must be positive"));
    }
    let target = ReleaseState::parse(&args.stage)
        .filter(|state| *state != ReleaseState::Draft)
        .ok_or_else(|| {
            invalid("stage must be agreed, in_progress, ready, published, closed or cancelled")
        })?;
    let build_id = args
        .build_id
        .as_deref()
        .map(normalize_build_id)
        .transpose()?;
    let reason = normalize_reason(args.reason.as_deref())?;
    let intent = StageIntent {
        release_id: args.release_id,
        base_revision: args.base_revision,
        stage: target.as_str(),
        build_id: build_id.clone(),
        reason: reason.clone(),
    };
    let key = key_hash(&args.idempotency_key);
    let hash = store::intent_hash("release.stage", &intent)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, true).await?;
    load_release(&mut tx, caller, &scope, args.release_id, false).await?;
    if let Some(result) = store::lookup_command(&mut tx, caller, &scope, &key, &hash, false).await?
    {
        tx.commit().await?;
        return Ok(result);
    }
    lock_journal(&mut tx, caller.owner_id).await?;
    let release = load_release(&mut tx, caller, &scope, args.release_id, true).await?;
    if release.revision != args.base_revision {
        return Err(conflict("Release changed; read release_get again"));
    }
    let current = store::release_state(&release)?;
    if current == target {
        if target == ReleaseState::Published {
            let Some(build_id) = build_id.as_deref() else {
                return Err(invalid("build_id is required to publish"));
            };
            if release.published_build_id.as_deref() != Some(build_id) {
                return Err(conflict(
                    "Release is already published with another build id",
                ));
            }
        }
        let result =
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?;
        store_command(
            &mut tx,
            caller,
            &scope,
            &key,
            &hash,
            "release.stage",
            &result,
        )
        .await?;
        tx.commit().await?;
        return Ok(result);
    }
    let result = match target {
        ReleaseState::Agreed => {
            if current != ReleaseState::Draft {
                return Err(conflict(format!(
                    "Cannot agree a release from state {}",
                    current.as_str()
                )));
            }
            let (snapshot, _) = store::load_snapshot(&mut tx, &release).await?;
            let request = open_release_request(
                &mut tx,
                caller,
                &release,
                ProposalOperation::Freeze,
                None,
                snapshot,
                reason,
                caller.call_id,
            )
            .await?;
            require_history(
                &mut tx,
                &release,
                "change_proposed",
                release.revision,
                current,
                "agent",
                Some(caller.conversation_id),
                Some(request),
                json!({
                    "operation": "freeze",
                    "base_revision": release.revision,
                    "request_id": request,
                }),
            )
            .await?;
            json!({
                "status": "pending_approval",
                "release_id": release.id,
                "request_id": request,
                "base_revision": release.revision,
                "hint": HINT_PENDING,
            })
        }
        ReleaseState::InProgress => {
            if current != ReleaseState::Agreed {
                return Err(conflict(format!(
                    "Cannot start work from state {}",
                    current.as_str()
                )));
            }
            sqlx::query(
                "update releases set state='in_progress', updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .execute(&mut *tx)
            .await?;
            require_history(
                &mut tx,
                &release,
                "stage_changed",
                release.revision,
                ReleaseState::InProgress,
                "agent",
                Some(caller.conversation_id),
                None,
                json!({"from":"agreed","to":"in_progress"}),
            )
            .await?;
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?
        }
        ReleaseState::Ready => {
            if current != ReleaseState::InProgress {
                return Err(conflict(format!(
                    "Cannot mark ready from state {}",
                    current.as_str()
                )));
            }
            let members = load_members(&mut *tx, release.id).await?;
            let readiness = compute_readiness(&mut *tx, &release, &members).await?;
            if readiness["ready"] != json!(true) {
                return Err(conflict(format!(
                    "Release is not ready: {}",
                    readiness["reasons"]
                )));
            }
            sqlx::query(
                "update releases set state='ready', updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .execute(&mut *tx)
            .await?;
            require_history(
                &mut tx,
                &release,
                "stage_changed",
                release.revision,
                ReleaseState::Ready,
                "agent",
                Some(caller.conversation_id),
                None,
                json!({"from":"in_progress","to":"ready"}),
            )
            .await?;
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?
        }
        ReleaseState::Published => {
            if current != ReleaseState::Ready {
                return Err(conflict(format!(
                    "Cannot publish from state {}",
                    current.as_str()
                )));
            }
            let Some(build_id) = build_id else {
                return Err(invalid("build_id is required to publish"));
            };
            let members = load_members(&mut *tx, release.id).await?;
            let readiness = compute_readiness(&mut *tx, &release, &members).await?;
            if readiness["ready"] != json!(true) {
                return Err(conflict(format!(
                    "Release is not ready: {}",
                    readiness["reasons"]
                )));
            }
            let evidence = latest_publication(
                &mut *tx,
                release.id,
                release.revision,
                release.project_id,
                Some(&build_id),
            )
            .await?
            .ok_or_else(|| {
                conflict(
                    "Publication evidence for this exact release, revision and build is required",
                )
            })?;
            sqlx::query(
                "update releases set state='published', published_build_id=$2,
                   updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .bind(&build_id)
            .execute(&mut *tx)
            .await?;
            require_history(
                &mut tx,
                &release,
                "published",
                release.revision,
                ReleaseState::Published,
                "agent",
                Some(caller.conversation_id),
                None,
                json!({
                    "build_id": build_id,
                    "source": evidence.source,
                    "verified": evidence.verified,
                    "evidence_id": evidence.id,
                }),
            )
            .await?;
            close_open_release_requests(&mut tx, release.id, "superseded", caller.call_id).await?;
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?
        }
        ReleaseState::Closed => {
            if current != ReleaseState::Published {
                return Err(conflict(format!(
                    "Cannot close a release from state {}",
                    current.as_str()
                )));
            }
            sqlx::query(
                "update releases set state='closed', updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("update release_members set controlling=false where release_id=$1")
                .bind(release.id)
                .execute(&mut *tx)
                .await?;
            close_open_release_requests(&mut tx, release.id, "superseded", caller.call_id).await?;
            require_final_history(
                &mut tx,
                &release,
                "closed",
                release.revision,
                ReleaseState::Closed,
                "agent",
                Some(caller.conversation_id),
                None,
                json!({"from":"published","to":"closed"}),
            )
            .await?;
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?
        }
        ReleaseState::Cancelled => {
            if !matches!(
                current,
                ReleaseState::Draft
                    | ReleaseState::Agreed
                    | ReleaseState::InProgress
                    | ReleaseState::Ready
            ) {
                return Err(conflict(format!(
                    "Cannot cancel a release from state {}",
                    current.as_str()
                )));
            }
            sqlx::query(
                "update releases set state='cancelled', updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("update release_members set controlling=false where release_id=$1")
                .bind(release.id)
                .execute(&mut *tx)
                .await?;
            close_open_release_requests(&mut tx, release.id, "superseded", caller.call_id).await?;
            require_final_history(
                &mut tx,
                &release,
                "cancelled",
                release.revision,
                ReleaseState::Cancelled,
                "agent",
                Some(caller.conversation_id),
                None,
                json!({"from": current.as_str(), "to": "cancelled"}),
            )
            .await?;
            view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?
        }
        ReleaseState::Draft => unreachable!(),
    };
    store_command(
        &mut tx,
        caller,
        &scope,
        &key,
        &hash,
        "release.stage",
        &result,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceArgs {
    idempotency_key: String,
    release_id: Uuid,
    base_revision: i64,
    kind: String,
    member_position: Option<i32>,
    build_id: Option<String>,
    note: Option<String>,
}

#[derive(Serialize)]
struct EvidenceIntent {
    release_id: Uuid,
    base_revision: i64,
    kind: String,
    member_position: Option<i32>,
    build_id: Option<String>,
    note: Option<String>,
}

pub(crate) async fn evidence(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: EvidenceArgs = crate::session_tools::parse_arguments("release_evidence", args)?;
    validate_key(&args.idempotency_key)?;
    if args.base_revision <= 0 {
        return Err(invalid("base_revision must be positive"));
    }
    let kind = match args.kind.as_str() {
        "readiness" => "readiness",
        "publication" => "publication",
        _ => return Err(invalid("kind must be readiness or publication")),
    };
    let build_id = args
        .build_id
        .as_deref()
        .map(normalize_build_id)
        .transpose()?;
    let note = args.note.as_deref().map(normalize_note).transpose()?;
    match kind {
        "readiness" => {
            if build_id.is_some() {
                return Err(invalid("Readiness evidence cannot name a build_id"));
            }
            if args.member_position.is_none_or(|position| position < 0) {
                return Err(invalid("Readiness evidence needs member_position"));
            }
            if note.is_none() {
                return Err(invalid("Readiness evidence needs a note"));
            }
        }
        _ => {
            if args.member_position.is_some() {
                return Err(invalid(
                    "Publication evidence cannot name a member_position",
                ));
            }
            if build_id.is_none() {
                return Err(invalid("Publication evidence needs build_id"));
            }
        }
    }
    let intent = EvidenceIntent {
        release_id: args.release_id,
        base_revision: args.base_revision,
        kind: kind.to_owned(),
        member_position: args.member_position,
        build_id: build_id.clone(),
        note: note.clone(),
    };
    let key = key_hash(&args.idempotency_key);
    let hash = store::intent_hash("release.evidence", &intent)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, true).await?;
    load_release(&mut tx, caller, &scope, args.release_id, false).await?;
    if let Some(result) = store::lookup_command(&mut tx, caller, &scope, &key, &hash, false).await?
    {
        tx.commit().await?;
        return Ok(result);
    }
    lock_journal(&mut tx, caller.owner_id).await?;
    let release = load_release(&mut tx, caller, &scope, args.release_id, true).await?;
    if release.revision != args.base_revision {
        return Err(conflict("Release changed; read release_get again"));
    }
    let state = store::release_state(&release)?;
    if kind == "readiness" {
        if !matches!(
            state,
            ReleaseState::Draft
                | ReleaseState::Agreed
                | ReleaseState::InProgress
                | ReleaseState::Ready
        ) {
            return Err(conflict("Readiness evidence is closed for this release"));
        }
        let members = load_members(&mut *tx, release.id).await?;
        let position = args.member_position.expect("validated");
        let member = members
            .iter()
            .find(|member| member.position == position)
            .ok_or_else(|| invalid("Unknown member_position"))?;
        if member.task_id.is_some() {
            return Err(invalid(
                "Readiness evidence is only for manual members; linked tasks use task state",
            ));
        }
    } else if state != ReleaseState::Ready {
        return Err(conflict("Publication evidence requires a ready release"));
    }
    let count: i64 = sqlx::query_scalar(
        "select count(*) from release_evidence where release_id=$1 and revision=$2",
    )
    .bind(release.id)
    .bind(release.revision)
    .fetch_one(&mut *tx)
    .await?;
    if count >= MAX_EVIDENCE_PER_REVISION {
        return Err(conflict("Too much evidence for this revision"));
    }
    let id = Uuid::now_v7();
    let row: EvidenceRow = sqlx::query_as(
        "insert into release_evidence
         (id,release_id,owner_id,memory_domain,project_id,revision,kind,source,verified,
          member_position,build_id,note,actor_conversation_id)
         values($1,$2,$3,$4,$5,$6,$7,'manual',false,$8,$9,$10,$11)
         returning id,release_id,project_id,revision,kind,source,verified,member_position,
                   build_id,note,actor_conversation_id,recorded_at",
    )
    .bind(id)
    .bind(release.id)
    .bind(release.owner_id)
    .bind(&release.memory_domain)
    .bind(release.project_id)
    .bind(release.revision)
    .bind(kind)
    .bind(args.member_position)
    .bind(&build_id)
    .bind(&note)
    .bind(caller.conversation_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(store::db_tool)?;
    let payload = if kind == "readiness" {
        json!({
            "kind": "readiness",
            "source": "manual",
            "verified": false,
            "member_position": args.member_position,
            "note": note,
        })
    } else {
        json!({
            "kind": "publication",
            "source": "manual",
            "verified": false,
            "project_id": release.project_id,
            "release_id": release.id,
            "revision": release.revision,
            "build_id": build_id,
            "note": note,
        })
    };
    require_history(
        &mut tx,
        &release,
        "evidence_recorded",
        release.revision,
        state,
        "agent",
        Some(caller.conversation_id),
        None,
        payload,
    )
    .await?;
    let detail =
        view_detail_locked(&mut tx, caller, &scope, release.id, DEFAULT_HISTORY_LIMIT).await?;
    let result = json!({
        "status": "recorded",
        "evidence": store::evidence_json(&row),
        "release": detail,
    });
    store_command(
        &mut tx,
        caller,
        &scope,
        &key,
        &hash,
        "release.evidence",
        &result,
    )
    .await?;
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadinessArgs {
    release_id: Uuid,
}

pub(crate) async fn readiness(
    ctx: &ToolContext,
    caller: &Caller,
    args: Value,
) -> Result<Value, ToolError> {
    let args: ReadinessArgs = crate::session_tools::parse_arguments("release_readiness", args)?;
    let mut tx = crate::db::begin(&ctx.pool).await?;
    let scope = authority::scope(&mut tx, caller, false).await?;
    let release = load_release(&mut tx, caller, &scope, args.release_id, false).await?;
    let members = load_members(&mut *tx, release.id).await?;
    let result = compute_readiness(&mut *tx, &release, &members).await?;
    tx.commit().await?;
    Ok(result)
}

/// Граница доверенного приёма факта публикации: только код хаба, не MCP и не HTTP.
pub async fn ingest_trusted_publication(
    pool: &sqlx::PgPool,
    owner_id: Uuid,
    domain: &str,
    identity: &super::PublicationIdentity,
    _correlation_id: Uuid,
) -> Result<Value, ToolError> {
    let build_id = normalize_build_id(&identity.build_id)?;
    let mut tx = crate::db::begin(pool).await?;
    crate::conversations::lock_owner(&mut tx, owner_id).await?;
    lock_journal(&mut tx, owner_id).await?;
    let release = load_release_owned(&mut tx, owner_id, identity.release_id, true)
        .await?
        .ok_or_else(hidden)?;
    if release.memory_domain != domain || release.project_id != identity.project_id {
        return Err(hidden());
    }
    if release.revision != identity.revision {
        return Err(conflict(
            "Publication fact belongs to another release revision",
        ));
    }
    let state = store::release_state(&release)?;
    if state == ReleaseState::Published {
        let existing = latest_publication(
            &mut *tx,
            release.id,
            release.revision,
            release.project_id,
            Some(&build_id),
        )
        .await?;
        if let Some(row) = existing.filter(|row| row.source == "trusted") {
            tx.commit().await?;
            return Ok(store::evidence_json(&row));
        }
        return Err(conflict(
            "Release is already published with another build or evidence",
        ));
    }
    if state != ReleaseState::Ready {
        return Err(conflict("Release is not ready for publication"));
    }
    let members = load_members(&mut *tx, release.id).await?;
    let readiness = compute_readiness(&mut *tx, &release, &members).await?;
    if readiness["ready"] != json!(true) {
        return Err(conflict("Release is not ready for publication"));
    }
    let count: i64 = sqlx::query_scalar(
        "select count(*) from release_evidence where release_id=$1 and revision=$2",
    )
    .bind(release.id)
    .bind(release.revision)
    .fetch_one(&mut *tx)
    .await?;
    if count >= MAX_EVIDENCE_PER_REVISION {
        return Err(conflict("Too much evidence for this revision"));
    }
    let id = Uuid::now_v7();
    let row: EvidenceRow = sqlx::query_as(
        "insert into release_evidence
         (id,release_id,owner_id,memory_domain,project_id,revision,kind,source,verified,
          member_position,build_id,note,actor_conversation_id)
         values($1,$2,$3,$4,$5,$6,'publication','trusted',true,null,$7,null,null)
         returning id,release_id,project_id,revision,kind,source,verified,member_position,
                   build_id,note,actor_conversation_id,recorded_at",
    )
    .bind(id)
    .bind(release.id)
    .bind(release.owner_id)
    .bind(&release.memory_domain)
    .bind(release.project_id)
    .bind(release.revision)
    .bind(&build_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(store::db_tool)?;
    sqlx::query(
        "update releases set state='published', published_build_id=$2,
           updated_at=clock_timestamp() where id=$1",
    )
    .bind(release.id)
    .bind(&build_id)
    .execute(&mut *tx)
    .await?;
    require_history(
        &mut tx,
        &release,
        "published",
        release.revision,
        ReleaseState::Published,
        "system",
        None,
        None,
        json!({
            "project_id": release.project_id,
            "release_id": release.id,
            "revision": release.revision,
            "build_id": build_id,
            "source": "trusted",
            "verified": true,
            "evidence_id": id,
        }),
    )
    .await?;
    let result = store::evidence_json(&row);
    tx.commit().await?;
    Ok(result)
}

#[derive(Deserialize)]
struct ChangeJob {
    request_id: Uuid,
}

struct Resolution {
    state: RequestState,
    reason: &'static str,
    text: String,
}

fn outcome_text(request: Uuid, outcome: &str, detail: &str) -> String {
    format!(
        "[canterlot] Your release_change request {request} was {outcome}. {detail} Read release_get; do not retry the same request."
    )
}

fn note_job(request: Uuid, resolution: &Resolution) -> Value {
    json!({
        "action": "note",
        "text": resolution.text,
        "origin": origin::with_event(
            origin::note_origin(0),
            origin::HubEvent::approval(resolution.reason, request, None, None),
        ),
        "dedupe_key": format!("release_change:{request}"),
    })
}

pub(crate) async fn queue_decision_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
) -> Result<Uuid, sqlx::Error> {
    subs::insert_job(
        conn,
        owner,
        parent,
        Utc::now(),
        &json!({"action": "release_change", "request_id": request}),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn history_job(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    kind: &str,
    revision: i64,
    state: ReleaseState,
    actor_kind: &str,
    actor_conversation_id: Option<Uuid>,
    request_id: Option<Uuid>,
    payload: Value,
) -> Result<(), sqlx::Error> {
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
        MAX_FINAL_HISTORY,
    )
    .await?
    {
        store::HistoryWrite::Written => Ok(()),
        store::HistoryWrite::Full => Err(sqlx::Error::Protocol("release_history_full".into())),
        store::HistoryWrite::TooLarge => {
            Err(sqlx::Error::Protocol("release_history_too_large".into()))
        }
    }
}

async fn deny_job(
    conn: &mut PgConnection,
    owner_id: Uuid,
    parent: Uuid,
    request_id: Uuid,
    proposal: &ReleaseProposal,
    message: Option<String>,
) -> Result<Resolution, SubmitError> {
    if let Some(release) = load_release_owned(conn, owner_id, proposal.release_id, false).await?
        && let Ok(state) = store::release_state(&release)
    {
        history_job(
            conn,
            &release,
            "change_refused",
            release.revision,
            state,
            "owner",
            Some(parent),
            Some(request_id),
            json!({
                "request_id": request_id,
                "base_revision": proposal.base_revision,
                "reason": "declined",
            }),
        )
        .await?;
    }
    let remark = message
        .filter(|text| !text.trim().is_empty())
        .map_or(String::new(), |text| format!(" The owner said: {text}"));
    Ok(Resolution {
        state: RequestState::Declined,
        reason: "declined",
        text: format!(
            "[canterlot] The owner declined your release_change request {request_id}. Nothing was changed.{remark} Read release_get; do not retry the same request."
        ),
    })
}

async fn validate_apply_links(
    conn: &mut PgConnection,
    owner_id: Uuid,
    before: &PromiseSnapshot,
    after: &PromiseSnapshot,
) -> Result<bool, sqlx::Error> {
    let existing: HashMap<Uuid, i64> = before
        .tasks
        .iter()
        .filter_map(|member| member.task_id.zip(member.revision))
        .collect();
    let mut expected = BTreeMap::new();
    for member in &after.tasks {
        if let Some(task_id) = member.task_id {
            let Some(revision) = member.revision.filter(|revision| *revision > 0) else {
                return Ok(false);
            };
            if existing.get(&task_id) == Some(&revision) {
                continue;
            }
            expected.insert(task_id, revision);
        }
    }
    if expected.is_empty() {
        return Ok(true);
    }
    let ids: Vec<Uuid> = expected.keys().copied().collect();
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(
        "select id,revision from plan_tasks where owner_id=$1
           and id=any($2) and archived_at is null
           and state in ('waiting','in_progress','in_review','blocked')
         order by number for update",
    )
    .bind(owner_id)
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.len() == expected.len()
        && rows
            .iter()
            .all(|(id, revision)| expected.get(id) == Some(revision)))
}

async fn check_links(
    conn: &mut PgConnection,
    parent: Uuid,
    release: &ReleaseRow,
    after: &PromiseSnapshot,
) -> Result<bool, sqlx::Error> {
    let mut linked = Vec::new();
    let mut missing = Vec::new();
    for member in &after.tasks {
        let Some(task_id) = member.task_id else {
            continue;
        };
        let Some(project_id) = release.project_id else {
            return Ok(false);
        };
        linked.push(task_id);
        let origin: Option<Uuid> =
            sqlx::query_scalar("select project_id from release_task_origins where task_id=$1")
                .bind(task_id)
                .fetch_optional(&mut *conn)
                .await?;
        match origin {
            Some(existing) if existing != project_id => return Ok(false),
            Some(_) => (),
            None => missing.push((task_id, project_id)),
        }
    }
    if !linked.is_empty() {
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from release_members
             where release_id<>$1 and controlling and task_id=any($2))",
        )
        .bind(release.id)
        .bind(linked)
        .fetch_one(&mut *conn)
        .await?;
        if taken {
            return Ok(false);
        }
    }
    for (task_id, project_id) in missing {
        sqlx::query(
            "insert into release_task_origins(task_id,project_id,origin_conversation_id)
             values($1,$2,$3) on conflict do nothing",
        )
        .bind(task_id)
        .bind(project_id)
        .bind(parent)
        .execute(&mut *conn)
        .await?;
    }
    Ok(true)
}

async fn replace_members_job(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    snapshot: &PromiseSnapshot,
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from release_members where release_id=$1")
        .bind(release.id)
        .execute(&mut *conn)
        .await?;
    for (position, member) in snapshot.tasks.iter().enumerate() {
        let member_project = if member.task_id.is_some() {
            release.project_id
        } else {
            None
        };
        sqlx::query(
            "insert into release_members
             (release_id,position,title,acceptance,task_id,task_revision,project_id,controlling)
             values($1,$2,$3,$4,$5,$6,$7,$5::uuid is not null)",
        )
        .bind(release.id)
        .bind(position as i32)
        .bind(&member.title)
        .bind(&member.acceptance)
        .bind(member.task_id)
        .bind(member.revision)
        .bind(member_project)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn save_revision_job(
    conn: &mut PgConnection,
    release_id: Uuid,
    revision: i64,
    snapshot: &PromiseSnapshot,
) -> Result<(), sqlx::Error> {
    let members = serde_json::to_value(&snapshot.tasks)
        .map_err(|_| sqlx::Error::Protocol("release_members_json".into()))?;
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
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn stale_job_history(
    conn: &mut PgConnection,
    release: &ReleaseRow,
    request_id: Uuid,
    base_revision: i64,
    state: ReleaseState,
    parent: Uuid,
    reason: &'static str,
) -> Result<(), sqlx::Error> {
    history_job(
        conn,
        release,
        "change_stale",
        release.revision,
        state,
        "owner",
        Some(parent),
        Some(request_id),
        json!({
            "request_id": request_id,
            "base_revision": base_revision,
            "reason": reason,
        }),
    )
    .await
}

async fn allow_job(
    conn: &mut PgConnection,
    owner_id: Uuid,
    parent: Uuid,
    request_id: Uuid,
    proposal: &ReleaseProposal,
) -> Result<Resolution, SubmitError> {
    events::lock_scope(conn, &EventScope::Conversations { owner_id }).await?;
    let Some(release) = load_release_owned(conn, owner_id, proposal.release_id, true).await? else {
        return Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "release_not_found",
            text: outcome_text(request_id, "not applied", "The release no longer exists."),
        });
    };
    let state = store::release_state(&release).map_err(|_| SubmitError::InvalidRequest {
        reason: "release_state",
    })?;
    if !store::conversation_has_authority(conn, &release, owner_id, parent).await? {
        history_job(
            conn,
            &release,
            "change_stale",
            release.revision,
            state,
            "owner",
            Some(parent),
            Some(request_id),
            json!({
                "request_id": request_id,
                "base_revision": proposal.base_revision,
                "reason": "release_authority_lost",
            }),
        )
        .await?;
        return Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "release_authority_lost",
            text: outcome_text(
                request_id,
                "not applied",
                "This session no longer has authority to change the release; nothing was applied.",
            ),
        });
    }
    let members = load_members(&mut *conn, release.id).await?;
    let current = snapshot_from(&release, &members);
    let size = serde_json::to_vec(&proposal.after).map_err(|_| SubmitError::InvalidRequest {
        reason: "release_payload",
    })?;
    if size.len() > MAX_PROMISE_BYTES {
        return Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_payload",
            text: outcome_text(request_id, "not applied", "The decision was malformed."),
        });
    }
    let stale = |reason: &'static str| Resolution {
        state: RequestState::SettingChanged,
        reason,
        text: outcome_text(
            request_id,
            "not applied",
            "The release changed while the card was open; the new revision was not changed. Read release_get and propose again.",
        ),
    };
    let closed = |reason: &'static str| Resolution {
        state: RequestState::DecisionNotApplied,
        reason,
        text: outcome_text(
            request_id,
            "not applied",
            "The release is closed for this decision; the new revision was not changed.",
        ),
    };
    match proposal.operation {
        ProposalOperation::Freeze => {
            if matches!(
                state,
                ReleaseState::Published | ReleaseState::Closed | ReleaseState::Cancelled
            ) {
                stale_job_history(
                    conn,
                    &release,
                    request_id,
                    proposal.base_revision,
                    state,
                    parent,
                    "release_closed",
                )
                .await?;
                return Ok(closed("release_closed"));
            }
            if state != ReleaseState::Draft
                || release.revision != proposal.base_revision
                || proposal.before.is_some()
                || proposal.after != current
            {
                stale_job_history(
                    conn,
                    &release,
                    request_id,
                    proposal.base_revision,
                    state,
                    parent,
                    "release_changed",
                )
                .await?;
                return Ok(stale("release_changed"));
            }
            sqlx::query(
                "update releases set state='agreed', agreed_revision=revision,
                   updated_at=clock_timestamp() where id=$1",
            )
            .bind(release.id)
            .execute(&mut *conn)
            .await?;
            history_job(
                conn,
                &release,
                "frozen",
                release.revision,
                ReleaseState::Agreed,
                "owner",
                Some(parent),
                Some(request_id),
                json!({"snapshot": &proposal.after}),
            )
            .await?;
            Ok(Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request_id,
                    "approved",
                    "The exact revision was frozen for work.",
                ),
            })
        }
        ProposalOperation::Change => {
            if matches!(
                state,
                ReleaseState::Published | ReleaseState::Closed | ReleaseState::Cancelled
            ) {
                stale_job_history(
                    conn,
                    &release,
                    request_id,
                    proposal.base_revision,
                    state,
                    parent,
                    "release_closed",
                )
                .await?;
                return Ok(closed("release_closed"));
            }
            let before = proposal.before.as_ref();
            if !matches!(
                state,
                ReleaseState::Agreed | ReleaseState::InProgress | ReleaseState::Ready
            ) || release.revision != proposal.base_revision
                || before != Some(&current)
                || proposal.after == current
            {
                stale_job_history(
                    conn,
                    &release,
                    request_id,
                    proposal.base_revision,
                    state,
                    parent,
                    "release_changed",
                )
                .await?;
                return Ok(stale("release_changed"));
            }
            let before = before.expect("checked");
            if !validate_apply_links(conn, owner_id, before, &proposal.after).await? {
                stale_job_history(
                    conn,
                    &release,
                    request_id,
                    proposal.base_revision,
                    state,
                    parent,
                    "release_changed",
                )
                .await?;
                return Ok(stale("release_changed"));
            }
            if !check_links(conn, parent, &release, &proposal.after).await? {
                return Ok(Resolution {
                    state: RequestState::DecisionNotApplied,
                    reason: "release_task_conflict",
                    text: outcome_text(
                        request_id,
                        "not applied",
                        "A task link conflicts with another project or release; nothing was applied.",
                    ),
                });
            }
            let new_revision = release.revision + 1;
            sqlx::query(
                "update releases set version=$2, goal=$3, revision=$4, state='agreed',
                   agreed_revision=$4, published_build_id=null, updated_at=clock_timestamp()
                 where id=$1",
            )
            .bind(release.id)
            .bind(&proposal.after.version)
            .bind(&proposal.after.goal)
            .bind(new_revision)
            .execute(&mut *conn)
            .await?;
            replace_members_job(conn, &release, &proposal.after).await?;
            save_revision_job(conn, release.id, new_revision, &proposal.after).await?;
            history_job(
                conn,
                &release,
                "change_approved",
                new_revision,
                ReleaseState::Agreed,
                "owner",
                Some(parent),
                Some(request_id),
                json!({
                    "before_revision": release.revision,
                    "snapshot": &proposal.after,
                }),
            )
            .await?;
            Ok(Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request_id,
                    "approved",
                    "The exact change was applied as a new agreed revision.",
                ),
            })
        }
    }
}

fn valid_proposal(proposal: &ReleaseProposal) -> bool {
    proposal.base_revision > 0
        && proposal.diff == diff_payload(proposal.before.as_ref(), &proposal.after)
        && proposal_hash(
            proposal.operation,
            proposal.base_revision,
            proposal.before.as_ref(),
            &proposal.after,
        )
        .ok()
        .is_some_and(|hash| hash.as_str() == proposal.content_hash.as_str())
}

pub async fn run_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent: Uuid,
    now: DateTime<Utc>,
    correlation: Uuid,
) -> Result<JobOutcome, SubmitError> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    crate::conversations::lock_owner(conn, job.owner_id).await?;
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(parent)
        .execute(&mut *conn)
        .await?;
    let trashed: Option<bool> = sqlx::query_scalar(
        "select trashed_at is not null from conversations where id=$1 and owner_id=$2",
    )
    .bind(parent)
    .bind(job.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    if trashed != Some(false) {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    }
    let row: Option<(RequestState, Value, Option<Value>)> = sqlx::query_as(
        "select state,request_payload,decision_payload from requests
         where id=$1 and conversation_id=$2 and kind='release_change' for update",
    )
    .bind(request_id)
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((RequestState::DecisionSaved, payload, decision)) = row else {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    };
    let proposal = serde_json::from_value::<ReleaseProposal>(payload)
        .ok()
        .filter(valid_proposal);
    let resolution = if let Some(proposal) = proposal {
        match decision.and_then(|value| serde_json::from_value::<DecisionPayload>(value).ok()) {
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Deny,
                message,
            }) => deny_job(conn, job.owner_id, parent, request_id, &proposal, message).await?,
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            }) => allow_job(conn, job.owner_id, parent, request_id, &proposal).await?,
            _ => Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_payload",
                text: outcome_text(request_id, "not applied", "The decision was malformed."),
            },
        }
    } else {
        Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_payload",
            text: outcome_text(request_id, "not applied", "The release card was malformed."),
        }
    };
    let _ = close_request_in_tx(
        conn,
        parent,
        request_id,
        RequestState::DecisionSaved,
        resolution.state,
        resolution.reason,
        correlation,
    )
    .await?;
    subs::insert_job(
        conn,
        job.owner_id,
        parent,
        now,
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(JobOutcome::Done(json!({
        "request_id": request_id,
        "outcome": resolution.state.as_str(),
        "reason": resolution.reason,
    })))
}

pub(crate) async fn abandon_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    payload: &Value,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(payload.clone()) else {
        return Ok(());
    };
    let owner: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(conversation)
        .fetch_one(&mut *conn)
        .await?;
    if close_request_in_tx(
        conn,
        conversation,
        request_id,
        RequestState::DecisionSaved,
        RequestState::DecisionNotApplied,
        "job_failed",
        correlation,
    )
    .await?
    {
        let resolution = Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "job_failed",
            text: outcome_text(
                request_id,
                "not applied",
                "The hub could not finish the release decision.",
            ),
        };
        subs::insert_job(
            conn,
            owner,
            conversation,
            Utc::now(),
            &note_job(request_id, &resolution),
        )
        .await?;
    }
    Ok(())
}
