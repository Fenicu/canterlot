use canterlot_proto::go_native_execution::valid_binding;
use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::{
    ApprovalError, ApprovalReceipt, Scope, binding_from_candidate, load_active_approval,
    load_generation, lock_machine_in_tx, resolve_live_candidate_with_incarnation,
    snapshot_matches_binding, valid_scope,
};
use crate::config::LimitsConfig;
use crate::go_named::{GoPricing, NamedError};
use crate::go_usage::{self, PublishedSnapshot, legacy_drain};
use crate::quota_lifecycle;
use crate::session::{NativeCommandScope, Registry};

/// Область доверенного соединения, закреплённая за воплощением реестра.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionControl {
    scope: Scope,
    incarnation: Uuid,
    pub(super) report_generation: u64,
}

impl ExecutionControl {
    /// Захватить воплощение для уже авторизованной области вызывающего.
    pub fn capture(registry: &Registry, scope: Scope) -> Option<Self> {
        let live = registry.native_catalog_snapshot(
            scope.owner,
            scope.machine,
            scope.control,
            scope.restore,
        )?;
        Some(Self {
            scope,
            incarnation: live.incarnation,
            report_generation: live.report_generation,
        })
    }

    pub(crate) fn scope(self) -> Scope {
        self.scope
    }

    pub fn incarnation(self) -> Uuid {
        self.incarnation
    }

    pub(super) fn command_scope(self) -> NativeCommandScope {
        NativeCommandScope {
            owner: self.scope.owner,
            machine: self.scope.machine,
            connection: self.scope.control,
            restore: self.scope.restore,
            incarnation: self.incarnation,
            report_generation: self.report_generation,
        }
    }
}

#[derive(Debug)]
pub enum ExecutionMeasurement {
    Free,
    Paid(Box<PublishedSnapshot>),
}

/// Факты для решения внутри текущей транзакции. Перед выдачей их получают заново.
#[derive(Debug)]
#[non_exhaustive]
pub struct ExecutionProof {
    pub approval: ApprovalReceipt,
    pub activation_epoch: Uuid,
    pub confirmation_id: Uuid,
    pub checked_at: DateTime<Utc>,
    pub measurement: ExecutionMeasurement,
    pub(super) control: ExecutionControl,
}

/// Текущая активация должна назначать эту машину и завершить старую эпоху.
pub(super) async fn verified_activation_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    account: &str,
) -> Result<Option<(Uuid, Uuid)>, sqlx::Error> {
    let Some(activation) =
        go_usage::load_named_activation_in_tx(conn, scope.owner, account).await?
    else {
        return Ok(None);
    };
    let (Some(epoch), Some(confirmation)) =
        (activation.activation_epoch, activation.confirmation_id)
    else {
        return Ok(None);
    };
    if epoch.is_nil()
        || confirmation.is_nil()
        || activation.polling_machine_id != Some(scope.machine)
        || !legacy_drain::cutover_in_tx(
            conn,
            Some(registry),
            scope.owner,
            account,
            true,
            Some(epoch),
        )
        .await?
    {
        return Ok(None);
    }
    Ok(Some((epoch, confirmation)))
}

/// Получить точную привязку и, для платной модели, текущий именованный замер.
/// Вызывать до замков машины, поколения пары и опроса. Решение и фиксация
/// вызывающего используют ту же транзакцию READ COMMITTED.
pub async fn prove_execution_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    proposed: &GoNativeExecutionBinding,
    limits: &LimitsConfig,
) -> Result<Option<ExecutionProof>, ApprovalError> {
    let scope = control.scope;
    if !valid_scope(scope)
        || !valid_binding(proposed)
        || proposed.target_machine_id != scope.machine.to_string()
        || proposed.restore_generation != scope.restore.to_string()
    {
        return Ok(None);
    }
    let isolation: String = sqlx::query_scalar("show transaction_isolation")
        .fetch_one(&mut **tx)
        .await?;
    if isolation != "read committed" {
        return Ok(None);
    }

    crate::conversations::lock_owner(tx, scope.owner).await?;
    if !lock_machine_in_tx(tx, scope.owner, scope.machine).await? {
        return Ok(None);
    }
    legacy_drain::lock_owner_in_tx(tx, scope.owner).await?;
    let Some(row) = load_generation(
        tx,
        scope.owner,
        scope.machine,
        &proposed.harness,
        &proposed.profile_name,
        true,
    )
    .await?
    else {
        return Ok(None);
    };
    if row.generation != proposed.pair_generation || row.usage_source != proposed.usage_source {
        return Ok(None);
    }
    go_usage::lock_poll_pair_in_tx(tx, scope.owner, &proposed.usage_source).await?;

    let live_catalog = || {
        registry
            .native_catalog_snapshot(scope.owner, scope.machine, scope.control, scope.restore)
            .filter(|live| live.incarnation == control.incarnation)
    };
    let Some(before) = live_catalog() else {
        return Ok(None);
    };
    {
        // Отзыв и смена реквизита сериализованы уже взятым замком машины.
        let Some(credential) = registry.control_credential_for_incarnation(
            scope.machine,
            scope.control,
            control.incarnation,
        ) else {
            return Ok(None);
        };
        if !crate::machines::credential_active(tx, scope.machine, &credential).await? {
            return Ok(None);
        }
    }
    let Some((candidate, incarnation)) =
        resolve_live_candidate_with_incarnation(tx, registry, scope, &proposed.profile_name)
            .await?
    else {
        return Ok(None);
    };
    let Some(binding) = binding_from_candidate(scope, incarnation, &candidate, row.generation)
    else {
        return Ok(None);
    };
    if incarnation != control.incarnation
        || !row.matches_binding(&binding)
        || binding.pins.native_profile_id.to_string() != proposed.native_profile_id
        || binding.pins.native_revision.to_string() != proposed.native_revision
        || binding.pins.source_profile_id.to_string() != proposed.source_profile_id
        || binding.pins.source_binding_revision.to_string() != proposed.source_binding_revision
        || binding.pins.account_revision != proposed.account_revision
        || !candidate
            .models
            .iter()
            .any(|model| model.model == proposed.model)
    {
        return Ok(None);
    }
    let Some(approval) = load_active_approval(
        tx,
        scope.owner,
        scope.machine,
        &binding.harness,
        &binding.profile_name,
    )
    .await?
    else {
        return Ok(None);
    };
    if !approval.matches_live_binding(&binding)
        || approval.request_id.to_string() != proposed.approval_request_id
    {
        return Ok(None);
    }
    let approval = approval.receipt()?;
    let price = match registry
        .named_authority()
        .resolve_price(tx, scope.owner, &proposed.model)
        .await
    {
        Ok(price) if price.to_wire() == proposed.pricing => price,
        Err(NamedError::Db(error)) => return Err(error.into()),
        _ => return Ok(None),
    };

    let account = &binding.pins.usage_source;
    let Some((epoch, confirmation)) =
        verified_activation_in_tx(tx, registry, scope, account).await?
    else {
        return Ok(None);
    };

    let checked_at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    let measurement = match price {
        GoPricing::Free => {
            if !go_usage::has_unique_poll_declaration_in_tx(tx, scope.owner, account, scope.machine)
                .await?
            {
                return Ok(None);
            }
            ExecutionMeasurement::Free
        }
        GoPricing::Paid => {
            let Ok(current) = quota_lifecycle::current_go_snapshot_in_tx(
                tx,
                scope.owner,
                account,
                checked_at,
                quota_lifecycle::snapshot_max_age(limits),
            )
            .await?
            else {
                return Ok(None);
            };
            let attempt = current.snapshot.attempt;
            if attempt <= approval.attempt_floor
                || !snapshot_matches_binding(&current, scope, &binding)
                || !go_usage::has_current_named_provenance_in_tx(tx, scope.owner, account, attempt)
                    .await?
            {
                return Ok(None);
            }
            ExecutionMeasurement::Paid(Box::new(current.snapshot))
        }
    };
    if !live_catalog().is_some_and(|after| after.report_generation == before.report_generation) {
        return Ok(None);
    }
    Ok(Some(ExecutionProof {
        approval,
        activation_epoch: epoch,
        confirmation_id: confirmation,
        checked_at,
        measurement,
        control: ExecutionControl {
            scope,
            incarnation: before.incarnation,
            report_generation: before.report_generation,
        },
    }))
}

impl ExecutionProof {
    #[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
    pub(super) fn command_scope(&self) -> NativeCommandScope {
        self.control.command_scope()
    }
}
