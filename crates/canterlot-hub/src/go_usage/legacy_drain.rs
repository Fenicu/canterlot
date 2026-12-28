//! Долговечное обязательство остановить старый опрос перед именованным.

use canterlot_proto::worker::v1::GoLegacyDrain;
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use crate::session::{ControlLease, LegacyPollRoute, Registry};

pub(crate) mod shutdown;

// Семь проверок обновления создают настоящую выдачу или расписание на
// промежуточной схеме. Сверяем весь префикс миграций на том же соединении:
// потеря представления на текущей базе не делает её старой, а после
// обновления даже уже открытый Control должен видеть запрет из 0244.
#[cfg(any(test, feature = "testkit"))]
async fn historical_native_schema(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    let applied: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(
        "select version, success, checksum from _sqlx_migrations
         where to_regclass('go_legacy_shutdown_scope') is null
           and to_regclass('go_legacy_shutdown') is null
         order by version",
    )
    .fetch_all(conn)
    .await?;
    let Some(&(last @ (232..=236 | 241..=242), _, _)) = applied.last() else {
        return Ok(false);
    };
    Ok(applied
        .iter()
        .map(|(version, success, checksum)| (*version, *success, checksum.as_slice()))
        .eq(crate::db::MIGRATOR
            .iter()
            .take_while(|m| m.version <= last)
            .map(|m| (m.version, true, m.checksum.as_ref()))))
}

#[cfg(test)]
pub(crate) mod retirement;

pub(crate) async fn record_exposure_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    account: &str,
    untracked: bool,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "insert into go_legacy_drain (owner_id,machine_id,account,untracked)
         values($1,$2,$3,$4)
         on conflict(owner_id,account,machine_id) do update
           set untracked=go_legacy_drain.untracked or excluded.untracked,
               exposed=true, exposure_generation=excluded.exposure_generation,
               request_epoch=null, connection_id=null, request_id=null, drained_epoch=null,
               request_incarnation=null, request_retirement=null,
               drained_incarnation=null, drained_retirement=null
         returning exposure_generation",
    )
    .bind(owner)
    .bind(machine)
    .bind(account)
    .bind(untracked)
    .fetch_one(conn)
    .await
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ControlledPoll {
    challenge: Uuid,
    generation: Uuid,
}

/// Под замками машины, владельца и пары. Проверяем всю цепочку до нового
/// резерва. Даже потерянный после COMMIT кадр считаем возможным запуском.
pub(crate) async fn reserve_poll_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    machine: Uuid,
    incarnation: Uuid,
    account: &str,
    untracked: bool,
) -> Result<Option<ControlledPoll>, sqlx::Error> {
    let mut accepted = None;
    if !untracked
        && let Some(route) = registry.legacy_poll_route(machine)
        && route.incarnation == incarnation
        && route.account == account
    {
        accepted = sqlx::query_scalar::<_, Uuid>(
            "select challenge from go_legacy_current_check($1,$2,$3)
             where verified_at is not null and poll_route=$4",
        )
        .bind(owner)
        .bind(machine)
        .bind(registry.legacy_retirement_instance())
        .bind(Json(route))
        .fetch_optional(&mut *conn)
        .await?;
    }
    let generation = record_exposure_in_tx(conn, owner, machine, account, untracked).await?;
    if let Some(challenge) = accepted {
        sqlx::query("update go_legacy_retirement set applied_generation=$2, frame_delivered=null where challenge=$1")
            .bind(challenge)
            .bind(generation)
            .execute(conn)
            .await?;
    }
    Ok(accepted.map(|challenge| ControlledPoll {
        challenge,
        generation,
    }))
}

/// Фиксируем только исход выдачи конкретного кадра. Даже отмена не откатывает
/// поколение. Изоляция действует до завершения всех возможных потомков.
pub(crate) async fn settle_poll(pool: &sqlx::PgPool, poll: ControlledPoll, delivered: bool) {
    let store = sqlx::query(
        "update go_legacy_retirement set frame_delivered=$3
         where challenge=$1 and applied_generation=$2 and frame_delivered is null",
    )
    .bind(poll.challenge)
    .bind(poll.generation)
    .bind(delivered)
    .execute(pool);
    match tokio::time::timeout(std::time::Duration::from_millis(150), store).await {
        Ok(Ok(result)) => {
            if result.rows_affected() != 0 {
                super::notify_poll_demand();
            }
        }
        _ => tracing::warn!(
            kind = "controlled_poll_settlement_failed",
            "legacy poll frame settlement unavailable"
        ),
    }
}

pub(crate) async fn current_retirement(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    machine: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("select go_legacy_current_retirement($1,$2,$3)")
        .bind(owner)
        .bind(machine)
        .bind(registry.legacy_retirement_instance())
        .fetch_one(conn)
        .await
}

pub(crate) async fn request_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    lease: &ControlLease,
    account: &str,
    epoch: Uuid,
    retirement: Option<Uuid>,
) -> Result<GoLegacyDrain, sqlx::Error> {
    let request_id = Uuid::now_v7();
    let connection = lease.report_link().connection_id;
    sqlx::query(
        "insert into go_legacy_drain
           (owner_id,machine_id,account,untracked,exposed,request_epoch,connection_id,request_id,
            request_incarnation,request_retirement)
         values($1,$2,$3,false,false,$4,$5,$6,$7,$8)
         on conflict(owner_id,account,machine_id) do update
           set request_epoch=excluded.request_epoch, connection_id=excluded.connection_id,
               request_id=excluded.request_id, request_incarnation=excluded.request_incarnation,
               request_retirement=excluded.request_retirement",
    )
    .bind(owner)
    .bind(lease.machine_id)
    .bind(account)
    .bind(epoch)
    .bind(connection)
    .bind(request_id)
    .bind(lease.key)
    .bind(retirement)
    .execute(conn)
    .await?;
    Ok(GoLegacyDrain {
        machine_shutdown: false,
        inspected_fence: String::new(),
        account: account.into(),
        connection_id: connection.to_string(),
        request_id: request_id.to_string(),
    })
}

pub(crate) async fn acknowledge_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    lease: &ControlLease,
    request: &GoLegacyDrain,
) -> Result<bool, sqlx::Error> {
    let connection = lease.report_link().connection_id;
    let Ok(request_id) = Uuid::parse_str(&request.request_id) else {
        return Ok(false);
    };
    if request.connection_id != connection.to_string() || !lease.is_current() {
        return Ok(false);
    }
    let changed = sqlx::query(
        "update go_legacy_drain d
         set drained_epoch=case when d.untracked and d.request_retirement is null
                                then d.drained_epoch else d.request_epoch end,
             drained_incarnation=d.request_incarnation, drained_retirement=d.request_retirement,
             request_id=null
         from quota_pair_lifecycle l
         where d.owner_id=$1 and d.machine_id=$2 and d.account=$3
           and d.connection_id=$4 and d.request_id=$5 and d.request_incarnation=$6
           and d.request_retirement is not distinct from go_legacy_current_retirement($1,$2,$7)
           and l.owner_id=d.owner_id and l.provider='opencode' and l.account=d.account
           and l.mode='named' and l.activation_epoch=d.request_epoch",
    )
    .bind(owner)
    .bind(lease.machine_id)
    .bind(&request.account)
    .bind(connection)
    .bind(request_id)
    .bind(lease.key)
    .bind(registry.legacy_retirement_instance())
    .execute(conn)
    .await?;
    Ok(changed.rows_affected() != 0)
}

/// Проверяется под замком пары по её текущей эпохе, даже если скан видел другой режим.
pub(super) async fn cutover_ready_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    candidate: &super::state::PollScanCandidate,
) -> Result<bool, sqlx::Error> {
    cutover_in_tx(
        conn,
        Some(registry),
        candidate.owner_id,
        &candidate.account,
        candidate.named,
        candidate.activation_epoch,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn cutover_matches_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    account: &str,
    named: bool,
    epoch: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    cutover_in_tx(conn, None, owner, account, named, epoch).await
}

pub(crate) async fn cutover_in_tx(
    conn: &mut PgConnection,
    registry: Option<&Registry>,
    owner: Uuid,
    account: &str,
    named: bool,
    epoch: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let mode_matches: Option<bool> = sqlx::query_scalar(
        "select case when l.mode='named' then
           $3 and l.activation_epoch is not null and l.activation_epoch=$4
         else not $3 end
         from (values ($1::uuid, $2::text)) as p(owner_id,account)
         left join quota_pair_lifecycle l
           on l.owner_id=p.owner_id and l.provider='opencode' and l.account=p.account",
    )
    .bind(owner)
    .bind(account)
    .bind(named)
    .bind(epoch)
    .fetch_one(&mut *conn)
    .await?;
    let mode_matches = mode_matches.unwrap_or(false);
    if !mode_matches || !named {
        return Ok(mode_matches);
    }

    // В этих проверках нет подтверждений вывода из эксплуатации. Сохраняем
    // проверку прежней эпохи и общего адреса. С 0239 также исключаем квитанции,
    // зависящие от отдельного подтверждения.
    #[cfg(any(test, feature = "testkit"))]
    if historical_native_schema(conn).await? {
        return sqlx::query_scalar(
            "select not exists (
               select from go_legacy_drain d
               where d.owner_id=$1 and d.account in ($2, '')
                 and (d.untracked or d.drained_epoch is distinct from $3
                      or to_jsonb(d)->>'drained_retirement' is not null))",
        )
        .bind(owner)
        .bind(account)
        .bind(epoch)
        .fetch_one(conn)
        .await;
    }

    #[derive(sqlx::FromRow)]
    struct Obligation {
        machine_id: Uuid,
        challenge: Option<Uuid>,
        poll_route: Option<Json<LegacyPollRoute>>,
        drained_incarnation: Option<Uuid>,
        machine_shutdown: bool,
        runner_verified: bool,
        runner_ack: Option<Uuid>,
        shutdown_incarnation: Option<Uuid>,
        shutdown_account: Option<String>,
    }
    let outstanding: Vec<Obligation> = sqlx::query_as(concat!(
        "select unresolved.machine_id, coalesce(c.challenge,proof.challenge) as challenge,
                proof.poll_route, drain_ack.drained_incarnation,
                exists(select from go_legacy_shutdown_scope where machine_id=unresolved.machine_id)
                    as machine_shutdown,
                runner.verified_at is not null as runner_verified,
                case when s.acknowledged_at is not null and s.request_account=''
                     and s.worker_fence is not null then s.request_incarnation end as runner_ack,
                case when c.verified and c.acknowledged and c.check_account=s.request_account
                     then s.request_incarnation end as shutdown_incarnation,
                s.request_account as shutdown_account
         from (
           select distinct d.machine_id from go_legacy_drain d
           where d.owner_id=$1 and d.account in ($2, '')
             and (d.untracked or d.drained_epoch is distinct from $3 or d.drained_retirement is not null)
           union select machine_id from go_legacy_shutdown_scope
             where owner_id=$1 and (obligations ? $2 or obligations ? '')
         ) unresolved
         left join go_legacy_shutdown s on s.machine_id=unresolved.machine_id and s.owner_id=$1
         left join go_current_runner_inspection runner on runner.machine_id=s.machine_id
         left join ", shutdown::latest_check!("$4"), "c on c.verified
         left join lateral go_legacy_current_check($1,unresolved.machine_id,$4) proof
           on s.machine_id is null and proof.verified_at is not null
          and (proof.poll_route is null or proof.named_sources ? $2)
         left join go_legacy_drain drain_ack
           on drain_ack.owner_id=$1 and drain_ack.machine_id=unresolved.machine_id and drain_ack.account=$2
          and drain_ack.drained_retirement=proof.challenge and drain_ack.drained_epoch=$3"
    ))
    .bind(owner)
    .bind(account)
    .bind(epoch)
    .bind(registry.map(Registry::legacy_retirement_instance))
    .fetch_all(conn)
    .await?;
    Ok(outstanding.into_iter().all(|row| {
        if row.runner_verified {
            return registry
                .is_some_and(|r| shutdown::runner_ready(r, row.machine_id, row.runner_ack));
        }
        let (Some(registry), Some(_)) = (registry, row.challenge) else {
            return false;
        };
        if row.machine_shutdown {
            return shutdown::route(registry, row.machine_id).is_ok_and(|route| {
                Some(route.incarnation) == row.shutdown_incarnation
                    && Some(route.account) == row.shutdown_account
            });
        }
        if let Some(Json(route)) = row.poll_route {
            return route.account != account
                && registry.legacy_poll_route(row.machine_id) == Some(route);
        }
        registry.legacy_retirement_route_drained(row.machine_id, account, row.drained_incarnation)
    }))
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
        "select exists(select 1 from go_legacy_admission_closed where owner_id=$1)
           or exists(select from go_legacy_shutdown_scope where owner_id=$1)",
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
           set exposure_generation=excluded.exposure_generation, untracked=true, exposed=true",
    )
    .bind(owner)
    .bind(machine)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

pub(crate) async fn close_unsuppressible_admission_in_tx(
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
