//! Синтетический проверяющий для испытаний остановки и изоляции.

use std::collections::BTreeMap;

use sqlx::{PgPool, types::Json};
use uuid::Uuid;

use crate::{
    installation::Installation,
    session::{LegacyPollRoute, Registry},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RetirementCheck {
    pub challenge: Uuid,
    pub machine: Uuid,
    pub installation: Installation,
    pub generations: BTreeMap<String, Uuid>,
    hub_instance: Uuid,
    poll_scope: Option<PollScope>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PollScope {
    route: LegacyPollRoute,
    named_sources: serde_json::Value,
}

/// Проверяющий должен удерживать исключительное право запуска на проверяемой
/// установке машины, включая дубликаты и пути отката. После выдачи одноразовой
/// проверки он должен независимо установить завершение всех прежних опросов
/// и их потомков, включая неизвестные адреса. Ограждение запуска должно
/// сохраняться после приёма доказательства. ACK живого потока проверяется отдельно.
pub(crate) struct VerifiedRetirement {
    check: RetirementCheck,
    evidence_id: Uuid,
    // Само завершение старых процессов не доказывает изоляцию новых.
    isolated: Option<PollScope>,
}

impl VerifiedRetirement {
    #[cfg(test)]
    pub(crate) fn for_test(check: RetirementCheck) -> Self {
        Self {
            check,
            evidence_id: Uuid::now_v7(),
            isolated: None,
        }
    }

    /// Отдельное утверждение проверяющего об изоляции каждого будущего опроса
    /// и всех его потомков от всех привязок в снимке на весь срок их жизни.
    /// Выдача кадра или ответ о лимитах не доказывают завершение процесса.
    #[cfg(test)]
    pub(crate) fn isolated_for_test(
        check: RetirementCheck,
        incarnation: Uuid,
        account: &str,
    ) -> Option<Self> {
        let scope = check.poll_scope.clone()?;
        if scope.route.incarnation != incarnation || scope.route.account != account {
            return None;
        }
        Some(Self {
            isolated: Some(scope),
            ..Self::for_test(check)
        })
    }
}

/// Сначала закрываем несовместимый допуск, чтобы проверка начиналась после ограждения хаба.
pub(crate) async fn begin(
    pool: &PgPool,
    registry: &Registry,
    installation: Installation,
    machine: Uuid,
) -> Result<Option<RetirementCheck>, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    if !lock_machine(&mut tx, installation.owner_id, machine).await? {
        return Ok(None);
    }
    super::lock_owner_in_tx(&mut tx, installation.owner_id).await?;
    super::close_unsuppressible_admission_in_tx(&mut tx, installation.owner_id).await?;
    let hub_instance = registry.legacy_retirement_instance();
    let challenge = Uuid::now_v7();
    let generations: Option<sqlx::types::Json<BTreeMap<String, Uuid>>> = sqlx::query_scalar(
        "insert into go_legacy_retirement
           (challenge, owner_id, machine_id, installation_id, restore_generation, hub_instance,
            database_oid, postmaster_start, journal_id, generations, fence)
         select $1, i.owner_id, m.id, i.installation_id, i.restore_generation, $6,
                (select oid from pg_database where datname=current_database()),
                pg_postmaster_start_time(), m.cj_journal_id,
                go_legacy_exposure_generations(i.owner_id, m.id), c.fence
         from installation i join machines m on m.owner_id=i.owner_id
         join go_legacy_admission_closed c on c.owner_id=i.owner_id
         where i.owner_id=$2 and m.id=$3 and i.installation_id=$4 and i.restore_generation=$5
           and exists (select 1 from go_legacy_drain d
                        where d.owner_id=i.owner_id and d.machine_id=m.id and d.exposed and d.untracked)
         returning generations",
    )
    .bind(challenge)
    .bind(installation.owner_id)
    .bind(machine)
    .bind(installation.installation_id)
    .bind(installation.restore_generation)
    .bind(hub_instance)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(sqlx::types::Json(generations)) = generations else {
        return Ok(None);
    };
    let mut poll_scope = None;
    if let Some(route) = registry.legacy_poll_route(machine)
        && route.owner == installation.owner_id
        && route.restore == installation.restore_generation
        && generations.contains_key(&route.account)
        && let Some(named_sources) =
            sqlx::query_scalar::<_, Option<serde_json::Value>>("select go_legacy_named_scope($1)")
                .bind(installation.owner_id)
                .fetch_one(&mut *tx)
                .await?
        && named_sources.get(&route.account).is_none()
    {
        poll_scope = Some(PollScope {
            route,
            named_sources,
        });
    }
    tx.commit().await?;
    Ok(Some(RetirementCheck {
        challenge,
        machine,
        installation,
        generations,
        hub_instance,
        poll_scope,
    }))
}

pub(crate) async fn accept(
    pool: &PgPool,
    registry: &Registry,
    proof: VerifiedRetirement,
) -> Result<bool, sqlx::Error> {
    let VerifiedRetirement {
        check,
        evidence_id,
        isolated,
    } = proof;
    let owner = check.installation.owner_id;
    if check.hub_instance != registry.legacy_retirement_instance() {
        return Ok(false);
    }
    let mut tx = crate::db::begin(pool).await?;
    if !lock_machine(&mut tx, owner, check.machine).await? {
        return Ok(false);
    }
    super::lock_owner_in_tx(&mut tx, owner).await?;
    if let Some(scope) = &isolated
        && (Some(scope) != check.poll_scope.as_ref()
            || registry.legacy_poll_route(check.machine).as_ref() != Some(&scope.route))
    {
        return Ok(false);
    }
    let verified = sqlx::query(
        "update go_legacy_retirement r set verifier_evidence_id=$7, verified_at=clock_timestamp(),
             poll_route=$9, named_sources=$10
         from go_legacy_current_check($1,$2,$3) c
         where r.sequence=c.sequence and c.challenge=$4 and c.verified_at is null
           and c.installation_id=$5 and c.restore_generation=$6 and c.generations=$8
           and ($9::jsonb is null or $10=go_legacy_named_scope($1))",
    )
    .bind(owner)
    .bind(check.machine)
    .bind(check.hub_instance)
    .bind(check.challenge)
    .bind(check.installation.installation_id)
    .bind(check.installation.restore_generation)
    .bind(evidence_id)
    .bind(Json(check.generations))
    .bind(isolated.as_ref().map(|scope| Json(&scope.route)))
    .bind(isolated.as_ref().map(|scope| &scope.named_sources))
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    tx.commit().await?;
    if verified {
        crate::go_usage::notify_poll_demand();
    }
    Ok(verified)
}

async fn lock_machine(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<bool, sqlx::Error> {
    let id: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(machine)
            .bind(owner)
            .fetch_optional(conn)
            .await?;
    Ok(id.is_some())
}
