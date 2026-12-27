//! Только ручной выбор. Замер не заменяет проверку цены, резерва, прав и выдачи.
use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use canterlot_proto::go_native_catalog::CAPABILITY_GO_NATIVE_CATALOG_V1;
use canterlot_proto::go_native_execution::offers_data_incarnation;
use canterlot_proto::worker::v1::GoNativeCatalogEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use super::{
    ApprovalError, ApprovalReceipt, PairBinding, Scope, approved_pair_in_tx,
    snapshot_matches_binding,
};
use crate::go_declarations::SourceState;
use crate::go_usage;
use crate::quota_lifecycle::CurrentGoSnapshot;
use crate::session::{NativeCatalogRead, Registry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoNativeChoiceStatus {
    Unsupported,
    SourceUnavailable,
    Unapproved,
    AwaitingMeasurement,
    /// Есть свежий именованный замер подтверждённой пары. Оплата и запуск не проверялись.
    Measured,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoNativeChoice {
    /// Публичная метка подписки из обзора лимитов.
    pub label: String,
    pub machine_id: Uuid,
    pub harness: String,
    pub model: String,
    pub effort: String,
    pub status: GoNativeChoiceStatus,
    /// Ссылка для сверки выбора. Не даёт права запустить профиль.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Решение владельца неизменно закреплено за поколением и обеими ревизиями.
/// Новое решение или повторная активация требуют нового выбора на телефоне.
pub(super) fn revision(request: Uuid, epoch: Uuid) -> String {
    let mut hash = Sha256::new();
    hash.update(b"canterlot:go-native-choice:v1:");
    hash.update(request.as_bytes());
    hash.update(epoch.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

async fn pairing(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    live: &NativeCatalogRead,
    entry: &GoNativeCatalogEntry,
    reading: Option<&CurrentGoSnapshot>,
) -> Result<(GoNativeChoiceStatus, Option<String>), sqlx::Error> {
    use GoNativeChoiceStatus::*;
    if !live.sources.iter().any(|source| {
        source.account == entry.usage_source && source.source_state == SourceState::Ready
    }) {
        return Ok((SourceUnavailable, None));
    }
    let Some((binding, receipt)) = approved_pair_in_tx(conn, registry, scope, &entry.profile_name)
        .await
        .map_err(|ApprovalError::Db(error)| error)?
    else {
        return Ok((Unapproved, None));
    };
    let account = &entry.usage_source;
    if !named_reading(conn, &binding, &receipt, reading).await? {
        return Ok((AwaitingMeasurement, None));
    }
    let Some(epoch) = go_usage::load_named_activation_in_tx(conn, scope.owner, account)
        .await?
        .and_then(|row| row.activation_epoch)
    else {
        return Ok((AwaitingMeasurement, None));
    };
    Ok((Measured, Some(revision(receipt.request_id, epoch))))
}

pub(super) async fn named_reading(
    conn: &mut PgConnection,
    binding: &PairBinding,
    receipt: &ApprovalReceipt,
    reading: Option<&CurrentGoSnapshot>,
) -> Result<bool, sqlx::Error> {
    let scope = binding.scope();
    let Some(current) = reading.filter(|current| {
        current.snapshot.attempt > receipt.attempt_floor
            && snapshot_matches_binding(current, scope, binding)
    }) else {
        return Ok(false);
    };
    // Даже свежая проба до перевода пары не является именованным замером.
    go_usage::has_current_named_provenance_in_tx(
        conn,
        scope.owner,
        &binding.pins.usage_source,
        current.snapshot.attempt,
    )
    .await
}

/// Читаем один снимок обзора. Проверка пары выполняется один раз на профиль
/// независимо от числа моделей и усилий. Все замеры уже прочитаны обзором.
pub(crate) async fn inventory_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    readings: &BTreeMap<String, CurrentGoSnapshot>,
) -> Result<Vec<GoNativeChoice>, sqlx::Error> {
    let mut result = Vec::new();
    let mut machines = registry.machines_with_capability(CAPABILITY_GO_NATIVE_CATALOG_V1);
    machines.sort_unstable();
    for machine in machines {
        let Some(control) = registry.connection_id(machine) else {
            continue;
        };
        let snapshot = || registry.native_catalog_snapshot(owner, machine, control, restore);
        let Some(live) = snapshot() else { continue };
        let Some(credential) =
            registry.control_credential_for_incarnation(machine, control, live.incarnation)
        else {
            continue;
        };
        if !crate::machines::credential_active(conn, machine, &credential).await? {
            continue;
        }
        let supported = registry
            .capabilities_for_connection(machine, control)
            .is_some_and(|caps| offers_data_incarnation(&caps));
        let scope = Scope {
            owner,
            machine,
            control,
            restore,
        };
        let mut choices = Vec::new();
        for entry in &live.catalog.entries {
            // Отсутствующие и незавершённые профили не задают точной цели.
            if entry.models.is_empty() {
                continue;
            }
            let (status, revision) = if supported {
                pairing(
                    conn,
                    registry,
                    scope,
                    &live,
                    entry,
                    readings.get(&entry.usage_source),
                )
                .await?
            } else {
                (GoNativeChoiceStatus::Unsupported, None)
            };
            for model in &entry.models {
                for effort in &model.efforts {
                    choices.push(GoNativeChoice {
                        label: entry.usage_source.clone(),
                        machine_id: machine,
                        harness: entry.harness.clone(),
                        model: model.model.clone(),
                        effort: effort.clone(),
                        status,
                        revision: revision.clone(),
                    });
                }
            }
        }
        // Замена отчёта во время SQL-проверок отменяет весь список этой машины.
        if snapshot().is_some_and(|after| {
            live.incarnation == after.incarnation
                && live.report_generation == after.report_generation
        }) {
            result.extend(choices);
        }
    }
    Ok(result)
}
