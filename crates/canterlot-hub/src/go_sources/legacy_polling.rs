//! Владелец удостоверяет завершение прежних процессов. Блокировку новых
//! опросов хаб и воркер обеспечивают независимо от этого решения.

use super::*;
use crate::{
    go_usage::legacy_drain::{self, shutdown},
    installation::Installation,
    session::Registry,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoLegacyPolling {
    pub admission_closed: bool,
    pub admission_machines: Vec<String>,
    pub machines: Vec<GoLegacyMachine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoLegacyMachine {
    pub machine_id: Uuid,
    pub name: Option<String>,
    pub accounts: Vec<String>,
    pub unknown_addresses: bool,
    pub closed: bool,
    pub status: String,
    pub preview: Option<String>,
    pub challenge: Option<Uuid>,
    pub expires_at: Option<String>,
}

#[derive(Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoLegacyAction {
    Begin,
    ConfirmExtinction,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GoLegacyDecision {
    pub machine_id: Uuid,
    pub action: GoLegacyAction,
    pub revision: String,
}

#[derive(sqlx::FromRow)]
struct State {
    machine_id: Uuid,
    name: Option<String>,
    journal: Option<Uuid>,
    generations: serde_json::Value,
    closed: bool,
    covered: bool,
    shutdown_id: Option<Uuid>,
    request_incarnation: Option<Uuid>,
    request_account: Option<String>,
    challenge: Option<Uuid>,
    verified: Option<bool>,
    check_incarnation: Option<Uuid>,
    check_account: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    acknowledged: Option<bool>,
    runner_scope: Option<serde_json::Value>,
    cloud: Option<bool>,
    inspectable: Option<bool>,
    runner_challenge: Option<Uuid>,
    runner_verified: bool,
    runner_expiry: Option<DateTime<Utc>>,
    runner_ack: Option<Uuid>,
}

pub(crate) async fn inventory(
    conn: &mut PgConnection,
    registry: &Registry,
    installation: Installation,
) -> Result<GoLegacyPolling, sqlx::Error> {
    let owner = installation.owner_id;
    let instance = registry.legacy_retirement_instance();
    let states: Vec<State> = sqlx::query_as(concat!(
        "with needed as (
            select machine_id from go_legacy_drain d where owner_id=$1 and exposed
             and (untracked or exists(select from quota_pair_lifecycle l where l.owner_id=$1
                  and l.provider='opencode' and l.mode='named' and l.account=d.account
                  and d.drained_epoch is distinct from l.activation_epoch))
            union select machine_id from go_legacy_shutdown_scope where owner_id=$1)
         select n.machine_id,m.name,m.cj_journal_id as journal,
                go_legacy_exposure_generations($1,n.machine_id) as generations,
                exists(select from go_legacy_shutdown_scope where machine_id=n.machine_id) as closed,
                go_legacy_exposure_generations($1,n.machine_id) ?& array(select jsonb_object_keys(s.obligations)) as covered,
                s.shutdown_id,s.request_incarnation,s.request_account,c.*,
                j.scope as runner_scope,j.cloud,j.inspectable,r.challenge as runner_challenge,
                r.verified_at is not null as runner_verified,r.expires_at as runner_expiry,
                case when s.acknowledged_at is not null and s.request_account=''
                     and s.worker_fence is not null then s.request_incarnation end as runner_ack
         from needed n left join machines m on m.id=n.machine_id and m.owner_id=$1
         left join go_legacy_shutdown s on s.machine_id=n.machine_id and s.owner_id=$1
         left join go_managed_runner_scope j on j.machine_id=n.machine_id and j.owner_id=$1
         left join go_current_runner_inspection r on r.machine_id=n.machine_id and r.owner_id=$1 and r.installation_id=$3 and r.restore_generation=$4
         left join ",
        shutdown::latest_check!("$2"),
        "c on c.installation_id=$3 and c.restore_generation=$4
         order by n.machine_id"
    ))
    .bind(owner)
    .bind(instance)
    .bind(installation.installation_id)
    .bind(installation.restore_generation)
    .fetch_all(&mut *conn)
    .await?;
    let fence: Option<Uuid> =
        sqlx::query_scalar("select fence from go_legacy_admission_closed where owner_id=$1")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    let admission: Vec<(Uuid, String)> =
        sqlx::query_as("select id,name from machines where owner_id=$1 order by id")
            .bind(owner)
            .fetch_all(&mut *conn)
            .await?;
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(conn)
        .await?;
    let mut machines = Vec::new();
    for state in states {
        let machine = state.machine_id;
        let mut accounts = BTreeSet::new();
        if let Some(keys) = state.generations.as_object() {
            accounts.extend(keys.keys().filter(|a| valid_account(a)).cloned());
        }
        let mut preview = None;
        let mut challenge = None;
        let mut expires_at = None;
        let route = shutdown::route(registry, machine);
        let status = match &route {
            _ if state.name.is_none() => "deleted",
            _ if state.runner_scope.is_some()
                && state.covered
                && (!state.closed || state.shutdown_id.is_some()) =>
            {
                let ready = shutdown::runner_ready(registry, machine, state.runner_ack);
                let cloud = state.cloud == Some(true);
                if state.runner_verified {
                    if ready { "confirmed" } else { "awaiting_ack" }
                } else if state.inspectable != Some(true) {
                    "cloud_busy"
                } else if state.runner_expiry.is_some_and(|until| until > now) {
                    if ready {
                        challenge = state.runner_challenge;
                        expires_at = state.runner_expiry.map(|at| at.to_rfc3339());
                        if cloud {
                            "runner_cloud_check"
                        } else {
                            "runner_check"
                        }
                    } else {
                        "awaiting_ack"
                    }
                } else if matches!(route, Err("offline"))
                    || route
                        .as_ref()
                        .is_ok_and(|r| r.account.is_empty() && r.interrupted_account.is_none())
                {
                    preview = Some(preview_hash(&serde_json::json!([
                        "runner_shutdown",
                        instance,
                        owner,
                        installation.installation_id,
                        installation.restore_generation,
                        machine,
                        state.runner_scope,
                        state.generations,
                        state.shutdown_id,
                        state.runner_challenge,
                        fence,
                        admission
                    ])));
                    if cloud {
                        "runner_cloud_begin"
                    } else {
                        "runner_begin"
                    }
                } else {
                    "uncertain"
                }
            }
            _ if !state.covered
                || state.journal.is_none()
                || (state.closed && state.shutdown_id.is_none()) =>
            {
                "uncertain"
            }
            Err(reason) => *reason,
            Ok(route) => {
                if !route.account.is_empty() {
                    accounts.insert(route.account.clone());
                }
                let interrupted = route.interrupted_account.is_some();
                accounts.extend(route.interrupted_account.iter().cloned());
                let ack = state.acknowledged == Some(true)
                    && state.request_incarnation == Some(route.incarnation)
                    && state.request_account.as_ref() == Some(&route.account);
                let same = state.check_account.as_ref() == Some(&route.account);
                if state.verified == Some(true) && same {
                    if ack { "confirmed" } else { "awaiting_ack" }
                } else if state.verified == Some(false)
                    && same
                    && state.check_incarnation == Some(route.incarnation)
                    && state.expires_at.is_some_and(|until| until > now)
                {
                    if ack {
                        challenge = state.challenge;
                        expires_at = state.expires_at.map(|at| at.to_rfc3339());
                        if interrupted {
                            "check_interrupted"
                        } else {
                            "check_processes"
                        }
                    } else {
                        "awaiting_ack"
                    }
                } else {
                    preview = Some(preview_hash(&serde_json::json!([
                        "legacy_shutdown",
                        instance,
                        owner,
                        installation.installation_id,
                        installation.restore_generation,
                        machine,
                        state.journal,
                        state.generations,
                        route.incarnation,
                        route.account,
                        route.interrupted_account,
                        state.shutdown_id,
                        state.challenge,
                        fence,
                        admission
                    ])));
                    if interrupted {
                        "interrupted"
                    } else if state.shutdown_id.is_some() {
                        "recheck"
                    } else {
                        "available"
                    }
                }
            }
        };
        machines.push(GoLegacyMachine {
            machine_id: machine,
            name: state.name,
            accounts: accounts.into_iter().collect(),
            unknown_addresses: state.generations.get("").is_some(),
            closed: state.closed,
            status: status.to_owned(),
            preview,
            challenge,
            expires_at,
        });
    }
    Ok(GoLegacyPolling {
        admission_closed: fence.is_some() || machines.iter().any(|m| m.closed),
        admission_machines: admission.into_iter().map(|(_, name)| name).collect(),
        machines,
    })
}

pub(crate) async fn decide(
    conn: &mut PgConnection,
    registry: &Registry,
    installation: Installation,
    body: &GoLegacyDecision,
) -> Result<(), GoSourcesError> {
    let owner = installation.owner_id;
    let machine = body.machine_id;
    let instance = registry.legacy_retirement_instance();
    let stale = || GoSourcesError::Stale("legacy_polling_changed");
    if matches!(body.action, GoLegacyAction::Begin) {
        shutdown::lock_intake(conn, machine, true).await?;
    }
    // Создание окна тоже берёт бюджет до строки машины.
    sqlx::query("select singleton from cloud_budget where cloud_machine_id=$1 for update")
        .bind(machine)
        .fetch_optional(&mut *conn)
        .await?;
    sqlx::query("select id from machines where owner_id=$1 and id=$2 for no key update")
        .bind(owner)
        .bind(machine)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(stale)?;
    legacy_drain::lock_owner_in_tx(conn, owner).await?;
    let current = inventory(conn, registry, installation)
        .await?
        .machines
        .into_iter()
        .find(|m| m.machine_id == machine)
        .ok_or_else(stale)?;
    let runner = current.status.starts_with("runner_");
    let route = shutdown::route(registry, machine);
    match body.action {
        GoLegacyAction::Begin => {
            if current.preview.as_ref() != Some(&body.revision) {
                return Err(stale());
            }
            legacy_drain::close_unsuppressible_admission_in_tx(conn, owner).await?;
            sqlx::query("insert into go_legacy_shutdown(owner_id,machine_id,obligations)
                values($1,$2,go_legacy_exposure_generations($1,$2))
                on conflict(machine_id) do update set obligations=go_legacy_shutdown.obligations || excluded.obligations,
                request_id=case when $3 then go_legacy_shutdown.request_id end,
                acknowledged_at=case when $3 then go_legacy_shutdown.acknowledged_at end")
                .bind(owner).bind(machine).bind(runner).execute(&mut *conn).await?;
            if runner {
                let saved = sqlx::query(
                    "insert into go_runner_inspections(owner_id,machine_id,shutdown_id,fence,
                        installation_id,restore_generation,database_oid,scope,obligations)
                     select s.owner_id,s.machine_id,s.shutdown_id,f.fence,$3,$4,
                        (select oid from pg_database where datname=current_database()),m.scope,s.obligations
                     from go_legacy_shutdown s join go_managed_runner_scope m using(owner_id,machine_id)
                     join go_legacy_admission_closed f using(owner_id)
                     where s.owner_id=$1 and s.machine_id=$2 and m.inspectable")
                    .bind(owner).bind(machine).bind(installation.installation_id)
                    .bind(installation.restore_generation).execute(&mut *conn).await?;
                return if saved.rows_affected() == 1 {
                    Ok(())
                } else {
                    Err(stale())
                };
            }
            let live = route.clone().map_err(GoSourcesError::Conflict)?;
            let result=sqlx::query(
                "insert into go_legacy_retirement(challenge,owner_id,machine_id,installation_id,
                    restore_generation,hub_instance,database_oid,postmaster_start,journal_id,
                    generations,fence,shutdown_id,check_incarnation,check_account,expires_at)
                 select gen_random_uuid(),i.owner_id,m.id,i.installation_id,i.restore_generation,$3,
                    (select oid from pg_database where datname=current_database()),pg_postmaster_start_time(),
                    m.cj_journal_id,go_legacy_exposure_generations(i.owner_id,m.id),f.fence,s.shutdown_id,
                    $6,$7,clock_timestamp()+interval '15 minutes'
                 from installation i join machines m on m.owner_id=i.owner_id
                 join go_legacy_admission_closed f on f.owner_id=i.owner_id
                 join go_legacy_shutdown s on s.machine_id=m.id and s.owner_id=i.owner_id
                 where i.owner_id=$1 and m.id=$2 and i.installation_id=$4 and i.restore_generation=$5")
                 .bind(owner).bind(machine).bind(instance).bind(installation.installation_id)
                 .bind(installation.restore_generation).bind(live.incarnation).bind(&live.account).execute(&mut *conn).await?;
            if result.rows_affected() != 1 {
                return Err(stale());
            }
        }
        GoLegacyAction::ConfirmExtinction => {
            let challenge = current.challenge.ok_or_else(stale)?;
            if challenge.to_string() != body.revision {
                return Err(stale());
            }
            if runner {
                let saved = sqlx::query(
                    "update go_runner_inspections r set verified_at=clock_timestamp()
                     from go_current_runner_inspection c
                     where c.challenge=$1 and c.owner_id=$2 and c.machine_id=$3
                       and c.challenge=r.challenge and c.expires_at>clock_timestamp()
                       and c.verified_at is null and c.installation_id=$4 and c.restore_generation=$5")
                    .bind(challenge).bind(owner).bind(machine).bind(installation.installation_id)
                    .bind(installation.restore_generation).execute(&mut *conn).await?;
                return if saved.rows_affected() == 1 && shutdown::route(registry, machine) == route
                {
                    Ok(())
                } else {
                    Err(stale())
                };
            }
            let live = route.clone().map_err(GoSourcesError::Conflict)?;
            let result=sqlx::query(
                "update go_legacy_retirement r set verified_at=clock_timestamp(),
                    verifier_evidence_id=gen_random_uuid(),worker_fence=s.worker_fence
                 from go_legacy_shutdown_check($1,$2,$3) c, go_legacy_shutdown s
                 where c.challenge=$4 and c.acknowledged and not c.verified and c.expires_at>clock_timestamp()
                   and r.challenge=c.challenge and r.installation_id=$5 and r.restore_generation=$6
                   and s.machine_id=$2 and s.request_incarnation=$7 and c.check_incarnation=$7
                   and s.request_account=$8 and c.check_account=$8")
                .bind(owner).bind(machine).bind(instance).bind(challenge).bind(installation.installation_id)
                .bind(installation.restore_generation).bind(live.incarnation).bind(&live.account).execute(&mut *conn).await?;
            if result.rows_affected() != 1 {
                return Err(stale());
            }
        }
    }
    let live = route.map_err(GoSourcesError::Conflict)?;
    crate::limits::emit_pair_invalidated(conn, owner, &live.account, Uuid::now_v7()).await?;
    if shutdown::route(registry, machine).as_ref() != Ok(&live) {
        return Err(stale());
    }
    Ok(())
}
