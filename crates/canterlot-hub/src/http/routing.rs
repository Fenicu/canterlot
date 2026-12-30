//! Политика маршрутизации владельца: чтение, правка и предпросмотр выбора.

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use super::{
    AppState,
    auth::{Correlation, IdempotencyKey, Owner},
    error::{ApiError, ErrorCode, ErrorDetails},
    extract::ApiJson,
};
use crate::{
    conversations::RouteRefusal,
    events::{self, NewEvent, Scope},
    go_accounts,
    go_intent::GoIntentInput,
    idempotency,
    session_tools::{
        go_selection::Actor,
        routing::{self, Considered, Decision, MachineHeadroom, Policy},
    },
};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(read, replace))
        .routes(routes!(preview))
}

/// Политика владельца: `null` — встроенная; ответ всегда несёт и встроенную.
#[derive(Serialize, ToSchema)]
pub struct RoutingPolicyView {
    pub policy: Option<Policy>,
    pub revision: i64,
    pub builtin: Policy,
}

/// Машина по умолчанию: последняя активная сессия владельца. Боковые чаты не участвуют:
/// их активность — это разговор о сессии, а не новая работа.
pub async fn default_machine(
    conn: &mut sqlx::PgConnection,
    owner_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select machine_id from conversations where owner_id=$1 and side_of is null
          order by last_activity_at desc nulls last, created_at desc limit 1",
    )
    .bind(owner_id)
    .fetch_optional(conn)
    .await
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingPolicyBody {
    /// `null` сбрасывает политику ко встроенной.
    #[schema(required = true)]
    pub policy: Option<Policy>,
    pub revision: i64,
}

fn policy_view(stored: Option<Policy>, revision: i64) -> RoutingPolicyView {
    RoutingPolicyView {
        policy: stored,
        revision,
        builtin: routing::builtin(),
    }
}

#[utoipa::path(get,path="/api/v1/routing-policy",tag="routing",responses((status=200,description="Политика маршрутизации владельца",body=RoutingPolicyView)))]
async fn read(State(s): State<AppState>, o: Owner) -> Result<Json<RoutingPolicyView>, ApiError> {
    let mut conn = s.pool.acquire().await?;
    let stored: Option<serde_json::Value> =
        sqlx::query_scalar("select routing_policy from owners where id=$1")
            .bind(o.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    let revision: i64 =
        sqlx::query_scalar("select routing_policy_revision from owners where id=$1")
            .bind(o.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    let policy = match stored {
        Some(value) => {
            Some(serde_json::from_value(value).map_err(|_| ApiError::new(ErrorCode::Internal))?)
        }
        None => None,
    };
    Ok(Json(policy_view(policy, revision)))
}

#[utoipa::path(put,path="/api/v1/routing-policy",tag="routing",params(("Idempotency-Key"=String,Header)),request_body=RoutingPolicyBody,responses((status=200,description="Политика сохранена",body=RoutingPolicyView),(status=409,description="Устаревшая ревизия",body=super::error::ErrorEnvelope)))]
async fn replace(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    Correlation(correlation): Correlation,
    ApiJson(b): ApiJson<RoutingPolicyBody>,
) -> Result<Json<RoutingPolicyView>, ApiError> {
    if let Some(policy) = b.policy.as_ref()
        && let Err(message) = routing::validate(policy)
    {
        return Err(
            ApiError::new(ErrorCode::RoutingPolicyInvalid).with_details(ErrorDetails {
                reason: Some(message),
                ..Default::default()
            }),
        );
    }
    let owner = o.owner_id;
    let policy = b.policy.clone();
    let revision = b.revision;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_routing_policy",
        &b,
        None,
        move |conn| {
            let policy = policy.clone();
            Box::pin(async move {
                crate::conversations::lock_owner(&mut *conn, owner).await?;
                let next = routing::save_policy(conn, owner, policy.as_ref(), Some(revision))
                    .await
                    .map_err(|error| match error {
                        routing::SavePolicyError::Invalid(message) => ApiError::new(
                            ErrorCode::RoutingPolicyInvalid,
                        )
                        .with_details(ErrorDetails {
                            reason: Some(message),
                            ..Default::default()
                        }),
                        routing::SavePolicyError::Conflict(_) => {
                            ApiError::new(ErrorCode::RoutingPolicyConflict)
                        }
                        routing::SavePolicyError::Db(error) => error.into(),
                    })?;
                events::append(
                    conn,
                    NewEvent {
                        scope: Scope::Conversations { owner_id: owner },
                        kind: "routing_policy_changed",
                        conversation_id: None,
                        execution_id: None,
                        payload: serde_json::json!({"revision": next}),
                        correlation_id: correlation,
                    },
                )
                .await?;
                Ok::<_, ApiError>(next)
            })
        },
    )
    .await?;
    let mut conn = s.pool.acquire().await?;
    let stored: Option<serde_json::Value> =
        sqlx::query_scalar("select routing_policy from owners where id=$1")
            .bind(owner)
            .fetch_one(&mut *conn)
            .await?;
    let policy = match stored {
        Some(value) => {
            Some(serde_json::from_value(value).map_err(|_| ApiError::new(ErrorCode::Internal))?)
        }
        None => None,
    };
    Ok(Json(policy_view(policy, outcome.value)))
}

/// Предпросмотр выбора для типа задачи; `workdir` переопределяет каталог последней сессии.
/// С `machine_id` это предпросмотр новой сессии владельца на этой машине: тот же выбор, что
/// сделает создание с `route`.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingPreviewBody {
    pub task_type: Option<String>,
    pub level: Option<String>,
    pub workdir: Option<String>,
    pub machine_id: Option<Uuid>,
    /// Режим разрешений новой сессии; только вместе с `machine_id`, без него — `bypass`.
    pub permission_mode: Option<String>,
    /// Выбор подписки Go для кандидата-модели Go; пусто — прежний путь, не Авто.
    pub go_intent: Option<GoIntentInput>,
    /// Прямой предпросмотр конкретной модели без сохранённого типа задачи.
    pub harness: Option<String>,
    pub model: Option<String>,
}

/// Решение маршрута и запас машины; та же форма, что у `route_preview`.
#[derive(Serialize, ToSchema)]
pub struct RoutingPreviewView {
    pub decision: Decision,
    pub machine: MachineHeadroom,
    pub guard: crate::session_tools::guard::GuardVerdict,
    pub considered: Vec<Considered>,
    /// Публичная трасса выбора подписки Go: пара, цена, M, K, нагрузка и отказы.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<serde_json::Value>)]
    pub go: Option<serde_json::Value>,
}

fn map_go_preview_error(error: go_accounts::GoAccountError) -> ApiError {
    match error {
        go_accounts::GoAccountError::Route(routing::RouteError::NoExecutor {
            considered,
            reset,
        }) => RouteRefusal::NoExecutor { considered, reset }.into(),
        go_accounts::GoAccountError::Route(routing::RouteError::UnknownTask { .. }) => {
            ApiError::new(ErrorCode::TaskTypeUnknown)
        }
        go_accounts::GoAccountError::Invalid(_) => ApiError::new(ErrorCode::InvalidRequest),
        go_accounts::GoAccountError::Db(error) => error.into(),
        _ => ApiError::new(ErrorCode::NoExecutorAvailable),
    }
}

#[utoipa::path(post,path="/api/v1/routing-policy/preview",tag="routing",request_body=RoutingPreviewBody,responses((status=200,description="Выбор маршрута и запас машины",body=RoutingPreviewView)))]
async fn preview(
    State(s): State<AppState>,
    o: Owner,
    ApiJson(b): ApiJson<RoutingPreviewBody>,
) -> Result<Json<RoutingPreviewView>, ApiError> {
    let direct = b.harness.is_some() || b.model.is_some();
    if direct
        && (b.task_type.is_some()
            || b.harness.is_none()
            || b.model.is_none()
            || b.go_intent.is_none())
    {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let task_type = if direct {
        None
    } else {
        let Some(task_type) = b.task_type.clone() else {
            return Err(ApiError::new(ErrorCode::InvalidRequest));
        };
        if task_type.trim().is_empty() || task_type.contains('\0') {
            return Err(ApiError::new(ErrorCode::InvalidRequest));
        }
        Some(task_type)
    };
    if b.level
        .as_deref()
        .is_some_and(|level| !routing::LEVELS.contains(&level))
        || (b.machine_id.is_none() && b.permission_mode.is_some())
    {
        return Err(ApiError::new(ErrorCode::InvalidRequest));
    }
    let mut conn = s.pool.acquire().await?;
    let (policy, revision) = routing::load_policy(&mut conn, o.owner_id).await?;
    if let Some(task_type) = &task_type
        && !policy.task_types.contains_key(task_type)
    {
        return Err(ApiError::new(ErrorCode::TaskTypeUnknown));
    }
    let (machine, request) = match b.machine_id {
        Some(machine) => {
            if !s.routing_enabled {
                return Err(RouteRefusal::Disabled.into());
            }
            crate::conversations::session_machine(&mut conn, o.owner_id, machine).await?;
            let request = if direct {
                routing::RouteRequest {
                    task_type: "__direct".to_owned(),
                    level: b.level.clone(),
                    parent_harness: String::new(),
                    parent_mode: String::new(),
                    explicit_mode: Some(
                        b.permission_mode
                            .clone()
                            .filter(|mode| !mode.is_empty())
                            .unwrap_or_else(|| {
                                crate::conversations::DEFAULT_PERMISSION_MODE.to_owned()
                            }),
                    ),
                    workdir: b.workdir.clone().unwrap_or_default(),
                    remote: false,
                }
            } else {
                routing::root_request(
                    task_type.as_deref().unwrap_or_default(),
                    b.level.as_deref(),
                    b.workdir.as_deref().unwrap_or_default(),
                    b.permission_mode.as_deref(),
                )
            };
            (machine, request)
        }
        None => {
            if direct {
                let machine = default_machine(&mut conn, o.owner_id)
                    .await?
                    .or(sqlx::query_scalar(
                        "select machine_id from machine_metrics order by observed_at desc limit 1",
                    )
                    .fetch_optional(&mut *conn)
                    .await?);
                let Some(machine) = machine else {
                    return Err(ApiError::new(ErrorCode::MachineUnavailable));
                };
                let workdir = match &b.workdir {
                    Some(workdir) => workdir.clone(),
                    None => sqlx::query_scalar(
                        "select workdir from conversations where id in (
                            select id from conversations where owner_id=$1
                            order by last_activity_at desc nulls last limit 1)",
                    )
                    .bind(o.owner_id)
                    .fetch_optional(&mut *conn)
                    .await?
                    .unwrap_or_default(),
                };
                let parent: Option<(String, String, Option<String>)> = sqlx::query_as(
                    "select harness,permission_mode,pending_settings->>'permission_mode' as pending_mode
                      from conversations where owner_id=$1
                      order by last_activity_at desc nulls last limit 1",
                )
                .bind(o.owner_id)
                .fetch_optional(&mut *conn)
                .await?;
                let (parent_harness, parent_mode, pending_mode) =
                    parent.unwrap_or_else(|| ("opencode".to_owned(), "owner".to_owned(), None));
                let request = routing::RouteRequest {
                    task_type: "__direct".to_owned(),
                    level: b.level.clone(),
                    parent_harness,
                    parent_mode: crate::session_tools::spawn::parent_mode(
                        &parent_mode,
                        pending_mode.as_deref(),
                    )
                    .to_owned(),
                    explicit_mode: None,
                    workdir,
                    remote: false,
                };
                (machine, request)
            } else {
                last_session_request(&mut conn, o.owner_id, &b).await?
            }
        }
    };
    let now = chrono::Utc::now();
    let headroom =
        routing::machine_headroom(&mut conn, machine, std::time::Duration::from_secs(120)).await?;
    // Экран владельца: ему кандидаты на уборку видны все.
    let guard = crate::session_tools::guard::check_in_tx(
        &mut conn, o.owner_id, machine, None, &s.guards, now,
    )
    .await?;
    if direct {
        let harness = b.harness.clone().unwrap_or_default();
        let model = b.model.clone().unwrap_or_default();
        let intent_input = b
            .go_intent
            .clone()
            .unwrap_or_else(|| GoIntentInput::explicit(""));
        intent_input
            .validate_for(&harness, &model)
            .map_err(|_| ApiError::new(ErrorCode::InvalidRequest))?;
        let context = crate::session_tools::spawn::named_context_for_machine(
            &mut conn,
            &s.registry,
            machine,
            s.limits.stale_after,
        )
        .await
        .map_err(|_| ApiError::new(ErrorCode::MachineUnavailable))?;
        let direct_query = go_accounts::GoDirectQuery {
            owner_id: o.owner_id,
            machine_id: machine,
            harness,
            model,
            effort: None,
            intent: intent_input.to_intent(),
            actor: Actor::Owner,
            now,
            stale: s.routing_stale,
            request,
        };
        let mut tx = crate::db::begin(&s.pool).await?;
        let preview = go_accounts::preview_direct_go_route_in_tx(&mut tx, &direct_query, &context)
            .await
            .map_err(map_go_preview_error)?;
        let _ = tx.rollback().await;
        let decision = preview.decision.clone().map_err(|error| match error {
            routing::RouteError::UnknownTask { .. } => ApiError::new(ErrorCode::TaskTypeUnknown),
            routing::RouteError::NoExecutor { considered, reset } => {
                RouteRefusal::NoExecutor { considered, reset }.into()
            }
        })?;
        let considered = decision.considered.clone();
        return Ok(Json(RoutingPreviewView {
            decision,
            machine: headroom,
            guard,
            considered,
            go: Some(go_accounts::preview_json(&preview)),
        }));
    }
    let task_type = task_type.unwrap_or_default();
    let intents = routing::candidate_intents(&policy, &task_type, b.go_intent.as_ref())
        .map_err(|_| ApiError::new(ErrorCode::InvalidRequest))?;
    let any_named = intents.iter().any(|intent| {
        !matches!(
            intent,
            crate::session_tools::go_selection::AccountIntent::Absent
        )
    });
    if any_named {
        let task_policy = policy
            .task_types
            .get(&task_type)
            .ok_or_else(|| ApiError::new(ErrorCode::TaskTypeUnknown))?;
        let _ = task_policy;
        let context = crate::session_tools::spawn::named_context_for_machine(
            &mut conn,
            &s.registry,
            machine,
            s.limits.stale_after,
        )
        .await
        .map_err(|_| ApiError::new(ErrorCode::MachineUnavailable))?;
        let query = go_accounts::GoRouteQuery {
            owner_id: o.owner_id,
            machine_id: machine,
            request,
            intents,
            actor: Actor::Owner,
            now,
            stale: s.routing_stale,
            force_busy: Vec::new(),
            schedule_rules: None,
        };
        let mut tx = crate::db::begin(&s.pool).await?;
        let preview = go_accounts::preview_go_route_in_tx(&mut tx, &query, &context)
            .await
            .map_err(map_go_preview_error)?;
        let _ = tx.rollback().await;
        let decision = preview.decision.clone().map_err(|error| match error {
            routing::RouteError::UnknownTask { .. } => ApiError::new(ErrorCode::TaskTypeUnknown),
            routing::RouteError::NoExecutor { considered, reset } => {
                RouteRefusal::NoExecutor { considered, reset }.into()
            }
        })?;
        let considered = decision.considered.clone();
        return Ok(Json(RoutingPreviewView {
            decision,
            machine: headroom,
            guard,
            considered,
            go: Some(go_accounts::preview_json(&preview)),
        }));
    }
    match routing::route_on_machine(
        &mut conn,
        o.owner_id,
        machine,
        &policy,
        revision,
        &request,
        s.routing_stale,
        now,
    )
    .await?
    {
        Ok(decision) => {
            let considered = decision.considered.clone();
            Ok(Json(RoutingPreviewView {
                decision,
                machine: headroom,
                guard,
                considered,
                go: None,
            }))
        }
        Err(routing::RouteError::UnknownTask { .. }) => {
            Err(ApiError::new(ErrorCode::TaskTypeUnknown))
        }
        Err(routing::RouteError::NoExecutor { considered, reset }) => {
            Err(RouteRefusal::NoExecutor { considered, reset }.into())
        }
    }
}

/// Предпросмотр без машины (экран политики): машина, каталог и режим последней сессии
/// владельца, как у запуска делегата из неё.
async fn last_session_request(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    b: &RoutingPreviewBody,
) -> Result<(Uuid, routing::RouteRequest), ApiError> {
    // Машина вызова: последняя активная сессия владельца, затем свежие метрики.
    let machine = default_machine(conn, owner).await?;
    let machine: Option<Uuid> = match machine {
        Some(machine) => Some(machine),
        None => {
            sqlx::query_scalar(
                "select machine_id from machine_metrics order by observed_at desc limit 1",
            )
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    let Some(machine) = machine else {
        return Err(ApiError::new(ErrorCode::MachineUnavailable));
    };
    let workdir = match &b.workdir {
        Some(workdir) => workdir.clone(),
        None => sqlx::query_scalar(
            "select workdir from conversations where id in (
                select id from conversations where owner_id=$1
                order by last_activity_at desc nulls last limit 1)",
        )
        .bind(owner)
        .fetch_optional(&mut *conn)
        .await?
        .unwrap_or_default(),
    };
    let parent: Option<(String, String, Option<String>)> = sqlx::query_as(
        "select harness,permission_mode,pending_settings->>'permission_mode' as pending_mode
          from conversations where owner_id=$1
          order by last_activity_at desc nulls last limit 1",
    )
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    let (parent_harness, parent_mode, pending_mode) =
        parent.unwrap_or_else(|| ("opencode".to_owned(), "owner".to_owned(), None));
    let request = routing::RouteRequest {
        task_type: b.task_type.clone().unwrap_or_default(),
        level: b.level.clone(),
        parent_harness,
        parent_mode: crate::session_tools::spawn::parent_mode(
            &parent_mode,
            pending_mode.as_deref(),
        )
        .to_owned(),
        explicit_mode: None,
        workdir,
        remote: false,
    };
    Ok((machine, request))
}
