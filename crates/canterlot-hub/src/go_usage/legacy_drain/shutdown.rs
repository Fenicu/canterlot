//! Запрет старого канала на всей машине. Квитанция относится к одному
//! воплощению Control и не заменяет проверку прежних процессов владельцем.

use super::*;
use crate::{installation::Installation, session::Availability};
use canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Route {
    pub incarnation: Uuid,
    pub account: String,
}

pub(crate) fn route(registry: &Registry, machine: Uuid) -> Result<Route, &'static str> {
    let channel = registry.legacy_control_channel(machine).ok_or("offline")?;
    if !channel
        .capabilities
        .iter()
        .any(|c| c == CAPABILITY_GO_LEGACY_SHUTDOWN_V1)
    {
        return Err("unsupported");
    }
    if channel.availability != Availability::Available
        || channel.report_sync_pending
        || channel.report_apply_pending
        || channel.disputed
    {
        return Err("uncertain");
    }
    let account = channel.announced_account.ok_or("uncertain")?;
    let scopes = channel.report_scopes.ok_or("uncertain")?;
    let mut known = scopes
        .iter()
        .filter(|(p, _)| p == "opencode")
        .map(|(_, a)| a);
    if known.next() != (!account.is_empty()).then_some(&account) || known.next().is_some() {
        return Err("uncertain");
    }
    Ok(Route {
        incarnation: channel.incarnation,
        account,
    })
}

pub(crate) async fn closed(conn: &mut PgConnection, machine: Uuid) -> Result<bool, sqlx::Error> {
    #[cfg(any(test, feature = "testkit"))]
    if historical_native_schema(conn).await? {
        return Ok(false);
    }
    sqlx::query_scalar("select exists(select from go_legacy_shutdown_scope where machine_id=$1)")
        .bind(machine)
        .fetch_one(conn)
        .await
}

// Замер мог уже попасть в очередь до решения владельца. Сериализуем
// его запись с началом перехода, даже если у пары ещё нет строки лимитов.
pub(crate) async fn lock_intake(
    conn: &mut PgConnection,
    machine: Uuid,
    begin_shutdown: bool,
) -> Result<(), sqlx::Error> {
    let key = format!("canterlot:legacy-go-intake:{machine}");
    sqlx::query(if begin_shutdown {
        "select pg_advisory_xact_lock(hashtextextended($1, 0))"
    } else {
        "select pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
    })
    .bind(key)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Target {
    challenge: Option<Uuid>,
    verified: bool,
}

// Для запроса, квитанции, экрана и допуска выбираем одну и ту же последнюю
// запись среди всех экземпляров хаба до проверки её пригодности. Сверяем
// снимок через исходный экземпляр, сохраняя проверку базы, ограждения,
// журнала и поколений. Между экземплярами переносим только решение владельца.
// s — строка go_legacy_shutdown. Квитанцию всегда сверяем с живым Control.
macro_rules! latest_check {
    ($instance:literal) => {
        concat!(
            " lateral (
                select c.*,r.installation_id,r.restore_generation
                from (select * from go_legacy_retirement
                      where owner_id=s.owner_id and machine_id=s.machine_id
                      order by sequence desc limit 1) r
                cross join lateral go_legacy_shutdown_check(s.owner_id,s.machine_id,r.hub_instance) c
                where c.challenge=r.challenge and r.journal_id is not null
                  and r.generations=s.obligations
                  and (c.verified or r.hub_instance=", $instance, ")
              ) "
        )
    };
}
pub(crate) use latest_check;

async fn current_target(
    conn: &mut PgConnection,
    registry: &Registry,
    installation: Installation,
    machine: Uuid,
    live: &Route,
) -> Result<Target, sqlx::Error> {
    Ok(sqlx::query_as(concat!(
        "select c.challenge,c.verified from go_legacy_shutdown s cross join ",
        latest_check!("$3"),
        " c where s.owner_id=$1 and s.machine_id=$2 and c.check_account=$4
          and (c.verified or c.check_incarnation=$5)
          and c.installation_id=$6 and c.restore_generation=$7"
    ))
    .bind(installation.owner_id)
    .bind(machine)
    .bind(registry.legacy_retirement_instance())
    .bind(&live.account)
    .bind(live.incarnation)
    .bind(installation.installation_id)
    .bind(installation.restore_generation)
    .fetch_optional(conn)
    .await?
    .unwrap_or(Target {
        challenge: None,
        verified: false,
    }))
}

pub(crate) async fn request(
    conn: &mut PgConnection,
    registry: &Registry,
    installation: Installation,
    lease: &ControlLease,
    account: &str,
    sent: Option<Target>,
) -> Result<Option<(GoLegacyDrain, Target)>, sqlx::Error> {
    let machine = lease.machine_id;
    let Ok(live) = route(registry, machine) else {
        return Ok(None);
    };
    if live.incarnation != lease.key || live.account != account {
        return Ok(None);
    }
    let target = current_target(conn, registry, installation, machine, &live).await?;
    if Some(target) == sent {
        return Ok(None);
    }
    let id = Uuid::now_v7();
    // Если пропала сама отметка в базе или изменился адрес, последующая
    // квитанция с прежним значением не должна оживить старую проверку.
    let result = sqlx::query(
        "update go_legacy_shutdown s set request_id=$2,request_incarnation=$3,request_account=$4,
         request_challenge=$5,request_verified=$6,acknowledged_at=null,
         shutdown_id=case when $5::uuid is null and exists (
            select from go_legacy_retirement r where r.owner_id=s.owner_id and r.machine_id=s.machine_id
            and r.shutdown_id=s.shutdown_id and r.verified_at is not null)
            then gen_random_uuid() else s.shutdown_id end
         where machine_id=$1 and owner_id=$7",
    )
    .bind(machine)
    .bind(id)
    .bind(lease.key)
    .bind(account)
    .bind(target.challenge)
    .bind(target.verified)
    .bind(installation.owner_id)
    .execute(conn)
    .await?;
    if result.rows_affected() != 1 || route(registry, machine).as_ref() != Ok(&live) {
        return Ok(None);
    }
    Ok(Some((
        GoLegacyDrain {
            account: account.into(),
            connection_id: lease.report_link().connection_id.to_string(),
            request_id: id.to_string(),
            machine_shutdown: true,
        },
        target,
    )))
}

pub(crate) async fn acknowledge(
    conn: &mut PgConnection,
    registry: &Registry,
    installation: Installation,
    lease: &ControlLease,
    request: &GoLegacyDrain,
    fence: &str,
) -> Result<bool, sqlx::Error> {
    let machine = lease.machine_id;
    let (Ok(live), Ok(marker), Ok(id)) = (
        route(registry, machine),
        Uuid::parse_str(fence),
        Uuid::parse_str(&request.request_id),
    ) else {
        return Ok(false);
    };
    if marker.is_nil()
        || marker.to_string() != fence
        || !request.machine_shutdown
        || live.incarnation != lease.key
        || request.account != live.account
        || request.connection_id != lease.report_link().connection_id.to_string()
    {
        return Ok(false);
    }
    let target = current_target(conn, registry, installation, machine, &live).await?;
    // Потеря отметки навсегда обесценивает прежнюю проверку, в том числе
    // при последующем возврате старой копии файла.
    let result = sqlx::query(
        "update go_legacy_shutdown
         set acknowledged_at=clock_timestamp(),request_id=null,worker_fence=$7,
             shutdown_id=case when worker_fence is not null and worker_fence<>$7
                              then gen_random_uuid() else shutdown_id end
         where owner_id=$1 and machine_id=$2 and request_id=$3 and request_incarnation=$4
           and request_account=$5 and request_challenge is not distinct from $6
           and request_verified=$8",
    )
    .bind(installation.owner_id)
    .bind(machine)
    .bind(id)
    .bind(lease.key)
    .bind(&live.account)
    .bind(target.challenge)
    .bind(marker)
    .bind(target.verified)
    .execute(conn)
    .await?;
    Ok(result.rows_affected() == 1 && route(registry, machine).as_ref() == Ok(&live))
}
