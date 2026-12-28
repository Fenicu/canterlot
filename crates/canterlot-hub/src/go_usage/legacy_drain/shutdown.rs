//! Запрет старого канала на всей машине. Квитанция относится к одному
//! воплощению Control и не заменяет проверку прежних процессов владельцем.

use super::*;
use crate::session::Availability;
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

pub(crate) async fn request(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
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
    let target: Target = sqlx::query_as(
        "select challenge,coalesce(verified,false) as verified
         from go_legacy_shutdown_check($1,$2,$3)",
    )
    .bind(owner)
    .bind(machine)
    .bind(registry.legacy_retirement_instance())
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(Target {
        challenge: None,
        verified: false,
    });
    if Some(target) == sent {
        return Ok(None);
    }
    let id = Uuid::now_v7();
    sqlx::query(
        "update go_legacy_shutdown set request_id=$2,request_incarnation=$3,request_account=$4,
        request_challenge=$5,request_verified=$6,acknowledged_at=null where machine_id=$1",
    )
    .bind(machine)
    .bind(id)
    .bind(lease.key)
    .bind(account)
    .bind(target.challenge)
    .bind(target.verified)
    .execute(conn)
    .await?;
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
    owner: Uuid,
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
    // Потеря отметки навсегда обесценивает прежнюю проверку, в том числе
    // при последующем возврате старой копии файла.
    let result=sqlx::query("update go_legacy_shutdown s
        set acknowledged_at=clock_timestamp(),request_id=null,worker_fence=$7,
            shutdown_id=case when worker_fence is not null and worker_fence<>$7
                             then gen_random_uuid() else shutdown_id end
        where owner_id=$1 and machine_id=$2 and request_id=$3 and request_incarnation=$4
          and request_account=$5 and request_challenge is not distinct from
            (select challenge from go_legacy_shutdown_check($1,$2,$6))
          and request_verified=coalesce((select verified from go_legacy_shutdown_check($1,$2,$6)),false)")
        .bind(owner).bind(machine).bind(id).bind(lease.key).bind(&live.account)
        .bind(registry.legacy_retirement_instance()).bind(marker).execute(conn).await?;
    Ok(result.rows_affected() == 1)
}
