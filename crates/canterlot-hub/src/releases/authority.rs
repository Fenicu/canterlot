//! Владелец удостоверяет экземпляр репозитория и конкретный разговор через
//! локальную команду хаба. MCP не принимает ни происхождение, ни путь.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{conflict, hidden, invalid};
use crate::session_tools::{Caller, ToolError, ToolErrorCode};

#[derive(clap::Args)]
pub struct Binding {
    /// Общий UUID проекта из учёта владельца.
    #[arg(long)]
    pub project: Uuid,
    /// UUID проверенного владельцем экземпляра репозитория на этой машине.
    #[arg(long)]
    pub repository: Uuid,
    #[arg(long)]
    pub machine: Uuid,
    #[arg(long)]
    pub conversation: Uuid,
    #[arg(long)]
    pub domain: String,
    #[arg(long)]
    pub workdir: String,
}

/// Повтор точного подтверждения допустим. Отзыв окончателен для этого разговора.
pub async fn bind(pool: &PgPool, owner: Uuid, b: &Binding) -> Result<(), ToolError> {
    if b.project.is_nil() || b.repository.is_nil() || b.workdir.is_empty() {
        return Err(invalid("Expected project, repository and workdir"));
    }
    let mut tx = crate::db::begin(pool).await?;
    crate::conversations::lock_owner(&mut tx, owner).await?;
    sqlx::query(
        "select 1 from conversations c join machines m on m.id=c.machine_id and m.owner_id=c.owner_id
         where c.id=$1 and c.owner_id=$2 and c.machine_id=$3 and c.memory_domain=$4 and c.workdir=$5
           and c.spawn_depth=0 and c.side_of is null and c.trashed_at is null and c.archived_at is null
         for share of c",
    )
    .bind(b.conversation).bind(owner).bind(b.machine).bind(&b.domain).bind(&b.workdir)
    .fetch_optional(&mut *tx).await?.ok_or_else(hidden)?;
    sqlx::query("insert into release_projects(id,owner_id,memory_domain) values($1,$2,$3) on conflict do nothing")
        .bind(b.project).bind(owner).bind(&b.domain).execute(&mut *tx).await?;
    sqlx::query("insert into release_origins(project_id,machine_id,repository_id)
                 select id,$2,$3 from release_projects where id=$1 and owner_id=$4 and memory_domain=$5
                 on conflict do nothing")
        .bind(b.project).bind(b.machine).bind(b.repository).bind(owner).bind(&b.domain)
        .execute(&mut *tx).await?;
    sqlx::query(
        "insert into release_bindings(conversation_id,project_id,machine_id,workdir)
                 select $1,o.project_id,o.machine_id,$4 from release_origins o
                 join release_projects p on p.id=o.project_id
                 where o.project_id=$2 and o.machine_id=$3 and o.repository_id=$5
                   and p.owner_id=$6 and p.memory_domain=$7
                 on conflict do nothing",
    )
    .bind(b.conversation)
    .bind(b.project)
    .bind(b.machine)
    .bind(&b.workdir)
    .bind(b.repository)
    .bind(owner)
    .bind(&b.domain)
    .execute(&mut *tx)
    .await?;
    // Конфликт любого из трёх ключей допустим лишь при совпадении всей цепочки.
    let verified = sqlx::query(
        "select 1 from release_bindings b join release_origins o using(project_id,machine_id)
         join release_projects p on p.id=b.project_id
         where b.conversation_id=$1 and b.project_id=$2 and b.machine_id=$3 and b.workdir=$4
           and o.repository_id=$5 and p.owner_id=$6 and p.memory_domain=$7 and b.revoked_at is null",
    )
    .bind(b.conversation).bind(b.project).bind(b.machine).bind(&b.workdir).bind(b.repository)
    .bind(owner).bind(&b.domain).fetch_optional(&mut *tx).await?;
    if verified.is_none() {
        return Err(conflict(
            "Project, repository or conversation already assigned",
        ));
    }
    tx.commit().await?;
    Ok(())
}

pub async fn revoke(
    pool: &PgPool,
    owner: Uuid,
    conversation: Uuid,
    project: Uuid,
) -> Result<(), ToolError> {
    let mut tx = crate::db::begin(pool).await?;
    crate::conversations::lock_owner(&mut tx, owner).await?;
    sqlx::query(
        "update release_bindings b set revoked_at=coalesce(revoked_at,clock_timestamp())
                 from release_projects p where b.conversation_id=$1 and b.project_id=$2
                   and b.project_id=p.id and p.owner_id=$3 returning b.conversation_id",
    )
    .bind(conversation)
    .bind(project)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(hidden)?;
    tx.commit().await?;
    Ok(())
}

pub(super) struct Scope {
    pub domain: String,
    pub project: Option<Uuid>,
}

/// Порядок как у смены настроек: очередь, затем разговор. FOR KEY SHARE
/// не препятствует смене режима, домена или ожидающих настроек.
pub(super) async fn scope(
    conn: &mut PgConnection,
    caller: &Caller,
    write: bool,
) -> Result<Scope, ToolError> {
    if write {
        crate::conversations::lock_owner(conn, caller.owner_id).await?;
        sqlx::query("select 1 from queue_state where conversation_id=$1 for share")
            .bind(caller.conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(hidden)?;
    }
    current_scope(conn, caller, write).await
}

async fn current_scope(
    conn: &mut PgConnection,
    caller: &Caller,
    write: bool,
) -> Result<Scope, ToolError> {
    let (domain, readonly): (String, bool) = sqlx::query_as(
        "select memory_domain,permission_mode='read_only' or coalesce(pending_settings->>'permission_mode','')='read_only'
         from conversations where id=$1 and owner_id=$2 and machine_id=$3 and memory_domain is not null
           and side_of is null and archived_at is null and trashed_at is null for share",
    )
    .bind(caller.conversation_id).bind(caller.owner_id).bind(caller.machine_id)
    .fetch_optional(&mut *conn).await?.ok_or_else(hidden)?;
    if write && readonly {
        return Err(ToolError::new(ToolErrorCode::ReadOnlySession));
    }
    let project = project_for(conn, caller).await?;
    Ok(Scope { domain, project })
}

async fn project_for(
    conn: &mut PgConnection,
    caller: &Caller,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "select b.project_id from release_bindings b join release_projects p on p.id=b.project_id
         join conversations c on c.id=b.conversation_id and c.owner_id=p.owner_id and c.memory_domain=p.memory_domain
         where c.id=$1 and c.owner_id=$2 and c.machine_id=$3 and c.machine_id=b.machine_id and c.workdir=b.workdir
           and c.spawn_depth=0 and c.side_of is null and c.trashed_at is null and c.archived_at is null
           and b.revoked_at is null for share of b,c",
    )
    .bind(caller.conversation_id).bind(caller.owner_id).bind(caller.machine_id)
    .fetch_optional(conn).await
}

/// Вызывается после блокировки всех переносимых строк. Обычная доска не
/// требует проекта. Для связанной достаточно допуска получателя: источник
/// может быть в корзине или уже лишён права вести выпуск.
pub(crate) async fn check_adoption(
    conn: &mut PgConnection,
    caller: &Caller,
    ids: &[Uuid],
) -> Result<(), ToolError> {
    let projects: Vec<Uuid> = sqlx::query_scalar(
        "select distinct project_id from release_task_origins where task_id=any($1)",
    )
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?;
    if projects.is_empty() {
        return Ok(());
    }
    // Обе строки разговоров уже удерживает plan.adopt. Захватывать за ними
    // очередь настроек нельзя: у смены прав порядок обратный.
    if projects.len() != 1 || current_scope(conn, caller, true).await?.project != Some(projects[0])
    {
        return Err(hidden());
    }
    Ok(())
}
