//! Частное свидетельство соглашения об отдельных квотах управляемых профилей Go v1.

use sqlx::PgConnection;
use uuid::Uuid;

use super::PairConfirmationExpectation;
use crate::go_usage::PublishedSnapshot;

/// Вызывается только после первой записи успешного подтверждения, под уже
/// взятыми замками владельца и пары. Читает соседние пары без их замков.
pub(super) async fn record_confirmation_in_tx(
    conn: &mut PgConnection,
    snapshot: &PublishedSnapshot,
    confirmation_id: Uuid,
    expected: Option<&PairConfirmationExpectation>,
) -> Result<(), sqlx::Error> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let Some(account_revision) = expected.source_account_revision else {
        return Ok(());
    };
    if expected.source_profile_id != Some(snapshot.profile_id)
        || expected.source_binding_revision != Some(snapshot.binding_revision)
    {
        return Ok(());
    }
    let attempt = i64::try_from(snapshot.attempt)
        .map_err(|_| sqlx::Error::InvalidArgument("invalid confirmed poll attempt".into()))?;
    sqlx::query(
        "with confirmed as (
           insert into go_confirmed_source_pins
             (owner_id, restore_generation, account, machine_id, profile_id, binding_revision,
              account_revision, declaration_lineage, activation_epoch, confirmation_id)
           select s.owner_id, s.restore_generation, s.account, s.machine_id, s.profile_id,
                  s.binding_revision, s.account_revision, s.declaration_lineage,
                  s.activation_epoch, s.confirmation_id
             from go_current_managed_named_sources s
             join go_usage_snapshots p on p.owner_id=s.owner_id and p.provider='opencode'
                 and p.account=s.account and p.attempt=$9 and p.poll_kind='trial'
                 and p.source_machine_id=s.machine_id and p.profile_id=s.profile_id
                 and p.binding_revision=s.binding_revision and p.source_revision=s.account_revision
                 and p.restore_generation=s.restore_generation and p.connection_id=s.connection_id
            where s.owner_id=$1 and s.account=$2 and s.confirmation_id=$3 and s.machine_id=$4
              and s.profile_id=$5 and s.binding_revision=$6 and s.account_revision=$7
              and s.restore_generation=$8
           returning id, owner_id, restore_generation, account, profile_id
         )
         insert into go_confirmed_source_edges
           (owner_id, restore_generation, earlier_pin, later_pin,
            earlier_binding_revision, earlier_account_revision)
         select confirmed.owner_id, confirmed.restore_generation, pin.id, confirmed.id,
                live.binding_revision, live.account_revision
           from confirmed
           join go_confirmed_source_pins pin
             on pin.owner_id=confirmed.owner_id and pin.restore_generation=confirmed.restore_generation
            and pin.account<>confirmed.account and pin.profile_id<>confirmed.profile_id
           join go_current_managed_named_sources live
             on live.owner_id=pin.owner_id and live.account=pin.account
            and live.restore_generation=pin.restore_generation
            and live.machine_id=pin.machine_id and live.profile_id=pin.profile_id
            and live.activation_epoch=pin.activation_epoch
            and live.confirmation_id=pin.confirmation_id
            and live.declaration_lineage=pin.declaration_lineage",
    )
    .bind(snapshot.owner_id)
    .bind(&snapshot.pair.account)
    .bind(confirmation_id)
    .bind(snapshot.machine_id)
    .bind(snapshot.profile_id)
    .bind(snapshot.binding_revision)
    .bind(account_revision)
    .bind(snapshot.restore_generation)
    .bind(attempt)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmedSource {
    pub(crate) owner_id: Uuid,
    pub(crate) restore_generation: Uuid,
    pub(crate) pin_id: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AssignmentEvidence {
    pub(crate) source: ConfirmedSource,
    pub(crate) through_pin_id: i64,
}

/// Точный уже проверенный источник назначаемого хода Go v1.
pub(crate) struct AssignmentSource<'a> {
    pub(crate) owner_id: Uuid,
    pub(crate) account: &'a str,
    pub(crate) machine_id: Uuid,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) account_revision: i64,
    pub(crate) activation_epoch: Uuid,
    pub(crate) restore_generation: Uuid,
}

/// Читает источник и границу одним снимком под уже взятым замком владельца.
/// Вызывающий сохраняет результат при первом назначении в той же транзакции.
pub(crate) async fn assignment_evidence_in_tx(
    conn: &mut PgConnection,
    source: &AssignmentSource<'_>,
) -> Result<Option<AssignmentEvidence>, sqlx::Error> {
    let matched: Option<(i64, i64)> = sqlx::query_as(
        "select pin.id, (select max(other.id) from go_confirmed_source_pins other
                         where other.owner_id=pin.owner_id
                           and other.restore_generation=pin.restore_generation)
           from go_current_managed_named_sources live
           join go_confirmed_source_pins pin
             on pin.owner_id=live.owner_id and pin.account=live.account
            and pin.restore_generation=live.restore_generation
            and pin.machine_id=live.machine_id and pin.profile_id=live.profile_id
            and pin.activation_epoch=live.activation_epoch
            and pin.confirmation_id=live.confirmation_id
            and pin.declaration_lineage=live.declaration_lineage
          where live.owner_id=$1 and live.account=$2 and live.machine_id=$3
            and live.profile_id=$4 and live.binding_revision=$5 and live.account_revision=$6
            and live.activation_epoch=$7 and live.restore_generation=$8",
    )
    .bind(source.owner_id)
    .bind(source.account)
    .bind(source.machine_id)
    .bind(source.profile_id)
    .bind(source.binding_revision)
    .bind(source.account_revision)
    .bind(source.activation_epoch)
    .bind(source.restore_generation)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(matched.map(|(pin_id, through_pin_id)| AssignmentEvidence {
        source: ConfirmedSource {
            owner_id: source.owner_id,
            restore_generation: source.restore_generation,
            pin_id,
        },
        through_pin_id,
    }))
}

/// Симметрично проверяет прямое ребро на сохранённой границе назначения.
/// Читает только свидетельство и поколение установки. Старый источник может
/// уже исчезнуть. Для текущего кандидата требуется отдельное точное сопоставление.
#[allow(
    dead_code,
    reason = "Проверка исторической нагрузки появится в следующем срезе"
)]
pub(crate) async fn separated_at_assignment_in_tx(
    conn: &mut PgConnection,
    assigned: AssignmentEvidence,
    candidate: ConfirmedSource,
) -> Result<bool, sqlx::Error> {
    let source = assigned.source;
    if source.owner_id != candidate.owner_id
        || source.restore_generation != candidate.restore_generation
    {
        return Ok(false);
    }
    let earlier = source.pin_id.min(candidate.pin_id);
    let later = source.pin_id.max(candidate.pin_id);
    if earlier == later || later > assigned.through_pin_id {
        return Ok(false);
    }
    sqlx::query_scalar(
        "select exists (
           select 1 from go_confirmed_source_edges e
           join installation i on i.restore_generation=e.restore_generation
           where e.owner_id=$1 and e.restore_generation=$2 and e.earlier_pin=$3 and e.later_pin=$4
         )",
    )
    .bind(source.owner_id)
    .bind(source.restore_generation)
    .bind(earlier)
    .bind(later)
    .fetch_one(&mut *conn)
    .await
}
