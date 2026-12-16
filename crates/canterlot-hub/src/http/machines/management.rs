//! Карточка привязанной машины. Коды привязки и удаление ожидающей машины остаются в enroll.
use super::{ApiError, ApiJson, ApiPath, AppState, ErrorCode, IdempotencyKey, Owner};
use crate::{http::auth::CurrentSession, idempotency, inplace_jobs, machines};
use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row, postgres::PgRow};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

pub(super) fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(set_archive))
        .routes(routes!(revoke_access))
}

pub(super) const MACHINE_WITH_ACCESS: &str =
    "select m.*, exists(select 1 from machine_credentials c
                         where c.machine_id=m.id and c.revoked_at is null) as access_active
     from machines m where m.id=$1 and m.owner_id=$2";

#[derive(Serialize, Deserialize, ToSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MachineAccess {
    Pending,
    Active,
    Revoked,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct MachineManagement {
    pub archived: bool,
    pub access: MachineAccess,
    pub revision: i64,
    /// Возможность отзыва из веба по типу машины. Занятость проверяется при подтверждении.
    pub revoke_supported: bool,
}

impl MachineManagement {
    pub(super) fn from_machine(row: &PgRow) -> Result<Self, sqlx::Error> {
        let pending: bool = row.try_get("pending_enrollment")?;
        Ok(Self {
            archived: row.try_get("archived")?,
            access: if pending {
                MachineAccess::Pending
            } else if row.try_get("access_active")? {
                MachineAccess::Active
            } else {
                MachineAccess::Revoked
            },
            revision: row.try_get("management_revision")?,
            revoke_supported: !pending
                && row.try_get::<&str, _>("role")? == machines::ROLE_WORKER
                && !row.try_get::<bool, _>("is_carrier")?
                && row.try_get::<Option<&str>, _>("slot")?.is_none(),
        })
    }
}

async fn read(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
) -> Result<MachineManagement, ApiError> {
    let row = sqlx::query(MACHINE_WITH_ACCESS)
        .bind(id)
        .bind(owner)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| ApiError::new(ErrorCode::MachineNotFound))?;
    Ok(MachineManagement::from_machine(&row)?)
}

async fn lock_enrolled(
    conn: &mut PgConnection,
    owner: Uuid,
    id: Uuid,
    revision: i64,
) -> Result<MachineManagement, ApiError> {
    sqlx::query("select id from machines where id=$1 and owner_id=$2 for no key update")
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| ApiError::new(ErrorCode::MachineNotFound))?;
    // Отдельный снимок после ожидания замка: виден и токен, сменившийся в соседней транзакции.
    let card = read(conn, owner, id).await?;
    if card.access == MachineAccess::Pending {
        return Err(ApiError::new(ErrorCode::InvalidState));
    }
    if card.revision != revision {
        return Err(ApiError::new(ErrorCode::VersionConflict));
    }
    Ok(card)
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineArchiveBody {
    pub archived: bool,
    pub revision: i64,
}

#[utoipa::path(put, path="/api/v1/machines/{id}/archive", tag="machines",
    params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)), request_body=MachineArchiveBody,
    responses((status=200,description="Видимость машины в основном списке",body=MachineManagement),
        (status=404,description="Машины нет у владельца"),
        (status=409,description="Машина ожидает подключения, карточка изменилась или ключ занят")))]
async fn set_archive(
    State(s): State<AppState>,
    o: Owner,
    IdempotencyKey(key): IdempotencyKey,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<MachineArchiveBody>,
) -> Result<Json<MachineManagement>, ApiError> {
    let owner = o.owner_id;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "put_machine_archive",
        &(id, body),
        None,
        move |conn| {
            Box::pin(async move {
                let card = lock_enrolled(conn, owner, id, body.revision).await?;
                if card.archived == body.archived {
                    return Ok(card);
                }
                sqlx::query("update machines set archived=$3 where id=$1 and owner_id=$2")
                    .bind(id)
                    .bind(owner)
                    .bind(body.archived)
                    .execute(&mut *conn)
                    .await?;
                read(conn, owner, id).await
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}

#[derive(Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineRevokeBody {
    pub confirm_machine_id: Uuid,
    pub confirm_disconnect: bool,
    pub revision: i64,
}

async fn require_idle(conn: &mut PgConnection, id: Uuid) -> Result<(), ApiError> {
    // Перезапуск держит очередь до создания исполнения. Под замком машины чужую очередь
    // не ждём: её владелец сам может ждать машину. Проверяем исполнения уже после замков.
    let queues = sqlx::query(
        "select q.conversation_id from queue_state q join conversations c on c.id=q.conversation_id
         where c.machine_id=$1 order by q.conversation_id for update of q nowait",
    )
    .bind(id)
    .execute(&mut *conn)
    .await;
    match queues {
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {
            return Err(ApiError::new(ErrorCode::MachineBusy));
        }
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let busy: bool = sqlx::query_scalar(
        "select exists(select 1 from executions e join conversations c on c.id=e.conversation_id
                        where c.machine_id=$1 and e.state not in ('stopped','failed','owner_lost'))
             or exists(select 1 from jobs
                        where (machine_id=$1 or carrier_id=$1 or requested_machine_id=$1)
                          and state not in ('succeeded','failed','timed_out','canceled','lost'))",
    )
    .bind(id)
    .fetch_one(conn)
    .await?;
    if busy {
        return Err(ApiError::new(ErrorCode::MachineBusy));
    }
    Ok(())
}

/// Сеанс браузера не привязан к машине. Не даём из него оборвать собственное исполнение,
/// работу несущей или управляемый раннер, которому облачное окно может выдать новый токен.
#[utoipa::path(post, path="/api/v1/machines/{id}/revoke", tag="machines",
    params(("id"=Uuid,Path),("Idempotency-Key"=String,Header)), request_body=MachineRevokeBody,
    responses((status=200,description="Доступ отозван, видимость не меняется",body=MachineManagement),
        (status=400,description="Нет подтверждения отключения этой машины"),
        (status=403,description="Нужен недавний вход владельца"),
        (status=404,description="Машины нет у владельца"),
        (status=409,description="Машина защищена или занята, карточка изменилась или ключ занят")))]
async fn revoke_access(
    State(s): State<AppState>,
    o: Owner,
    session: CurrentSession,
    IdempotencyKey(key): IdempotencyKey,
    ApiPath(id): ApiPath<Uuid>,
    ApiJson(body): ApiJson<MachineRevokeBody>,
) -> Result<Json<MachineManagement>, ApiError> {
    session.require_fresh()?;
    let owner = o.owner_id;
    let outcome = idempotency::run_in_tx(
        &s.pool,
        owner,
        &key,
        "post_machine_revoke",
        &(id, body),
        None,
        move |conn| {
            Box::pin(async move {
                if body.confirm_machine_id != id || !body.confirm_disconnect {
                    return Err(ApiError::new(ErrorCode::InvalidRequest));
                }
                // Чужой идентификатор не должен даже занимать замок задач этой машины.
                read(conn, owner, id).await?;
                // Как в revoke_in_tx: сначала замок задач, потом строка машины. Оба до коммита.
                inplace_jobs::lock_machine(conn, id).await?;
                let card = lock_enrolled(conn, owner, id, body.revision).await?;
                if !card.revoke_supported {
                    return Err(ApiError::new(ErrorCode::InvalidState));
                }
                if card.access == MachineAccess::Revoked {
                    return Ok(card);
                }
                require_idle(conn, id).await?;
                machines::revoke_in_tx(conn, id).await?;
                read(conn, owner, id).await
            })
        },
    )
    .await?;
    Ok(Json(outcome.value))
}
