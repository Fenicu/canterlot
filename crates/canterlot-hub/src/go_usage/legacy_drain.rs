//! Долговечное обязательство остановить старый опрос перед именованным.

use canterlot_proto::worker::v1::GoLegacyDrain;
use sqlx::PgConnection;
use uuid::Uuid;

pub(crate) async fn record_exposure_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    untracked: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_legacy_drain (owner_id,machine_id,account,untracked)
         values($1,$2,$3,$4)
         on conflict(owner_id,account,machine_id) do update
           set untracked=go_legacy_drain.untracked or excluded.untracked,
               exposure_generation=excluded.exposure_generation,
               request_epoch=null, connection_id=null, request_id=null, drained_epoch=null",
    )
    .bind(owner)
    .bind(machine)
    .bind(account)
    .bind(untracked)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn request_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    account: &str,
    epoch: Uuid,
) -> Result<GoLegacyDrain, sqlx::Error> {
    let request_id = Uuid::now_v7();
    sqlx::query(
        "insert into go_legacy_drain
           (owner_id,machine_id,account,untracked,request_epoch,connection_id,request_id)
         values($1,$2,$3,false,$4,$5,$6)
         on conflict(owner_id,account,machine_id) do update
           set request_epoch=excluded.request_epoch, connection_id=excluded.connection_id,
               request_id=excluded.request_id",
    )
    .bind(owner)
    .bind(machine)
    .bind(account)
    .bind(epoch)
    .bind(connection)
    .bind(request_id)
    .execute(conn)
    .await?;
    Ok(GoLegacyDrain {
        account: account.into(),
        connection_id: connection.to_string(),
        request_id: request_id.to_string(),
    })
}

pub(crate) async fn acknowledge_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    request: &GoLegacyDrain,
) -> Result<bool, sqlx::Error> {
    let Ok(request_id) = Uuid::parse_str(&request.request_id) else {
        return Ok(false);
    };
    let changed = sqlx::query(
        "update go_legacy_drain d
         set drained_epoch=case when d.untracked then d.drained_epoch else d.request_epoch end,
             request_id=null
         from quota_pair_lifecycle l
         where d.owner_id=$1 and d.machine_id=$2 and d.account=$3
           and d.connection_id=$4 and d.request_id=$5
           and l.owner_id=d.owner_id and l.provider='opencode' and l.account=d.account
           and l.mode='named' and l.activation_epoch=d.request_epoch",
    )
    .bind(owner)
    .bind(machine)
    .bind(&request.account)
    .bind(connection)
    .bind(request_id)
    .execute(conn)
    .await?;
    Ok(changed.rows_affected() != 0)
}

/// Проверяется под замком пары по её текущей эпохе, даже если скан видел другой режим.
pub(super) async fn cutover_ready_in_tx(
    conn: &mut PgConnection,
    candidate: &super::state::PollScanCandidate,
) -> Result<bool, sqlx::Error> {
    cutover_matches_in_tx(
        conn,
        candidate.owner_id,
        &candidate.account,
        candidate.named,
        candidate.activation_epoch,
    )
    .await
}

pub(crate) async fn cutover_matches_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
    named: bool,
    epoch: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select case when l.mode='named' then
           $3 and l.activation_epoch is not null and l.activation_epoch=$4 and not exists (
             select 1 from go_legacy_drain d
              where d.owner_id=l.owner_id and d.account in (l.account, '')
                and (d.untracked or d.drained_epoch is distinct from l.activation_epoch)
           )
         else not $3 end
         from (values ($1::uuid, $2::text)) as p(owner_id,account)
         left join quota_pair_lifecycle l
           on l.owner_id=p.owner_id and l.provider='opencode' and l.account=p.account",
    )
    .bind(owner)
    .bind(account)
    .bind(named)
    .bind(epoch)
    .fetch_one(conn)
    .await
}

/// После замка машины и до замка пары. Этот же замок берёт допуск старого воркера.
pub(crate) async fn lock_owner_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("select id from owners where id=$1 for no key update")
        .bind(owner)
        .fetch_one(conn)
        .await?;
    Ok(())
}

pub(crate) async fn admit_unsuppressible_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<bool, sqlx::Error> {
    lock_owner_in_tx(conn, owner).await?;
    let closed: bool = sqlx::query_scalar(
        "select exists(select 1 from go_legacy_admission_closed where owner_id=$1)",
    )
    .bind(owner)
    .fetch_one(&mut *conn)
    .await?;
    if closed {
        return Ok(false);
    }
    sqlx::query(
        "insert into go_legacy_drain (owner_id,machine_id,account,untracked)
         values($1,$2,'',true)
         on conflict(owner_id,account,machine_id) do update
           set exposure_generation=excluded.exposure_generation, untracked=true",
    )
    .bind(owner)
    .bind(machine)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

pub(super) async fn close_unsuppressible_admission_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_legacy_admission_closed(owner_id) values($1) on conflict do nothing",
    )
    .bind(owner)
    .execute(conn)
    .await?;
    Ok(())
}
