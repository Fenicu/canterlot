use sqlx::PgConnection;
use uuid::Uuid;

use super::TurnWorkload;
use crate::quota_identity::QuotaPair;

// Архив принадлежит базовой нагрузке по метке или по UUID из состояния
// опроса. Живые назначения и остатки завершений входят в неё только по метке.
macro_rules! base_workload_ctes {
    () => {
        "with poll as (
            select source_profile_id
              from go_usage_poll_state
             where owner_id=$1 and provider=$2 and account=$3
         ), live as (
            select count(*) filter (
                     where billing='paid' and state in ('assigned','active','uncertain')
                   ) as paid,
                   count(*) filter (
                     where billing='free' and state in ('assigned','active','uncertain')
                   ) as free,
                   count(*) filter (where billing='paid' and state='uncertain') as uncertain
              from quota_turn_assignments
             where owner_id=$1 and subscription=$2 and account=$3
         ), purged as (
            select coalesce(sum(a.unresolved_paid),0)::bigint as paid
              from go_purged_paid_workload a
              left join poll p on true
             where a.owner_id=$1 and a.subscription=$2
               and (a.account=$3 or a.source_profile_id=p.source_profile_id)
         ), base as (
            select live.paid, live.free, live.uncertain, purged.paid as purged_paid,
                   (select coalesce(sum(outstanding_paid),0)::bigint
                      from go_completed_paid_workload
                     where owner_id=$1 and provider=$2 and account=$3) as completed_paid
              from live cross join purged
         )"
    };
}

type BaseCounts = (i64, i64, i64, i64, i64);

fn base_workload((paid, free, uncertain, purged, completed): BaseCounts) -> TurnWorkload {
    // Архивный неопределённый ход занимает один платный слот.
    let purged_paid = u64::try_from(purged).unwrap_or(u64::MAX);
    TurnWorkload {
        active_paid: u64::try_from(paid)
            .unwrap_or(u64::MAX)
            .saturating_add(purged_paid),
        awaiting_reflection_paid: u64::try_from(completed).unwrap_or(0),
        free: u64::try_from(free).unwrap_or(u64::MAX),
        uncertain_paid: u64::try_from(uncertain)
            .unwrap_or(u64::MAX)
            .saturating_add(purged_paid),
    }
}

fn validate_candidate(owner_id: Uuid, pair: &QuotaPair) -> Result<(), sqlx::Error> {
    if owner_id.is_nil() || pair.validate().is_err() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid turn workload pair".into(),
        ));
    }
    Ok(())
}

/// Счётчики нагрузки пары по различимым ходам. Завершённые платные ходы ждут
/// отражения, пока их completion_seq больше покрытой границы успешного снимка.
pub async fn turn_workload_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
) -> Result<TurnWorkload, sqlx::Error> {
    validate_candidate(owner_id, pair)?;
    let row = sqlx::query_as(concat!(base_workload_ctes!(), " select * from base"))
        .bind(owner_id)
        .bind(&pair.subscription)
        .bind(&pair.account)
        .fetch_one(conn)
        .await?;
    Ok(base_workload(row))
}

#[allow(
    dead_code,
    reason = "Платный автовыбор будет подключён отдельным изменением"
)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HistoricalSource {
    pub(crate) account: String,
    pub(crate) profile_id: Option<Uuid>,
    pub(crate) confirmed_pin_id: Option<i64>,
    pub(crate) live_paid: u64,
    pub(crate) unreflected_paid: u64,
    pub(crate) purged_paid: u64,
}

#[allow(
    dead_code,
    reason = "Платный автовыбор будет подключён отдельным изменением"
)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WorkloadSnapshot {
    pub(crate) base: TurnWorkload,
    pub(crate) additional: Vec<HistoricalSource>,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    paid: i64,
    free: i64,
    uncertain: i64,
    purged_paid: i64,
    completed_paid: i64,
    historical_account: Option<String>,
    profile_id: Option<Uuid>,
    confirmed_pin_id: Option<i64>,
    historical_live: i64,
    historical_completed: i64,
    historical_purged: i64,
}

/// Читает базу и возможную платную нагрузку других источников одним снимком.
/// Доказательство независимости привязано к исходной границе назначения.
#[allow(
    dead_code,
    reason = "Платный автовыбор будет подключён отдельным изменением"
)]
pub(crate) async fn historical_workload_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
) -> Result<WorkloadSnapshot, sqlx::Error> {
    validate_candidate(owner_id, pair)?;
    // Непрерывная ротация сохраняет пин через declaration_lineage. Точное
    // текущее объявление и поколение установки уже проверяет представление.
    let rows = sqlx::query_as::<_, SnapshotRow>(concat!(
        base_workload_ctes!(),
        ", candidate as (
            select pin.id, pin.restore_generation
              from go_current_managed_named_sources s
              join go_confirmed_source_pins pin
                on pin.owner_id=s.owner_id and pin.account=s.account
               and pin.restore_generation=s.restore_generation and pin.machine_id=s.machine_id
               and pin.profile_id=s.profile_id and pin.activation_epoch=s.activation_epoch
               and pin.confirmation_id=s.confirmation_id
               and pin.declaration_lineage=s.declaration_lineage
             where $2='opencode' and s.owner_id=$1 and s.account=$3
         ), cohorts(account, profile_id, pin_id, cutoff, restore_generation, class, units) as (
            select account, completion_profile_id, confirmed_source_pin_id, through_pin_id,
                   completion_restore_generation, 'live', count(*)
              from quota_turn_assignments
             where owner_id=$1 and subscription=$2 and account<>$3
               and billing='paid' and state in ('assigned','active','uncertain')
             group by account, completion_profile_id, confirmed_source_pin_id, through_pin_id,
                      completion_restore_generation
            union all
            select account, source_profile_id, confirmed_source_pin_id, through_pin_id,
                   restore_generation, 'completed', outstanding_paid
              from go_completed_paid_workload
             where owner_id=$1 and provider=$2 and account<>$3
            union all
            select a.account, a.source_profile_id, a.confirmed_source_pin_id, a.through_pin_id,
                   null::uuid, 'purged', a.unresolved_paid
              from go_purged_paid_workload a
              left join poll p on true
             where a.owner_id=$1 and a.subscription=$2 and a.account<>$3
               and (a.source_profile_id=p.source_profile_id) is not true
         ), additional as (
            select h.account, h.profile_id, h.pin_id,
                   coalesce(sum(h.units) filter (where h.class='live'),0)::bigint as live,
                   coalesce(sum(h.units) filter (where h.class='completed'),0)::bigint as completed,
                   coalesce(sum(h.units) filter (where h.class='purged'),0)::bigint as purged
              from cohorts h
             where not exists (
                 select 1
                   from candidate c
                   join go_confirmed_source_pins historical_pin
                     on historical_pin.id=h.pin_id and historical_pin.owner_id=$1
                    and historical_pin.restore_generation=c.restore_generation
                    and historical_pin.account=h.account and historical_pin.profile_id=h.profile_id
                   join go_confirmed_source_edges e
                     on e.owner_id=$1 and e.restore_generation=c.restore_generation
                    and e.earlier_pin=least(h.pin_id,c.id)
                    and e.later_pin=greatest(h.pin_id,c.id)
                  where e.later_pin<=h.cutoff
                    and (h.class='purged' or h.restore_generation=c.restore_generation)
             )
             group by h.account,h.profile_id,h.pin_id
         )
         select base.*, a.account as historical_account, a.profile_id, a.pin_id as confirmed_pin_id,
                coalesce(a.live,0) as historical_live,
                coalesce(a.completed,0) as historical_completed,
                coalesce(a.purged,0) as historical_purged
           from base
           left join additional a on true
          order by a.account,a.profile_id,a.pin_id"
    ))
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(conn)
    .await?;
    let first = rows.first().ok_or(sqlx::Error::RowNotFound)?;
    let base = base_workload((
        first.paid,
        first.free,
        first.uncertain,
        first.purged_paid,
        first.completed_paid,
    ));
    let additional = rows
        .into_iter()
        .filter_map(|row| {
            Some(HistoricalSource {
                account: row.historical_account?,
                profile_id: row.profile_id,
                confirmed_pin_id: row.confirmed_pin_id,
                live_paid: u64::try_from(row.historical_live).unwrap_or(u64::MAX),
                unreflected_paid: u64::try_from(row.historical_completed).unwrap_or(u64::MAX),
                purged_paid: u64::try_from(row.historical_purged).unwrap_or(u64::MAX),
            })
        })
        .collect();
    Ok(WorkloadSnapshot { base, additional })
}
