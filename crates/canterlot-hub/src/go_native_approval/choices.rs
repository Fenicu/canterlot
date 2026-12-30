//! Публичные варианты выбора. Замер не заменяет проверку цены, резерва, прав и выдачи.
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
    proof::verified_activation_in_tx, snapshot_matches_binding,
};
use crate::go_declarations::SourceState;
use crate::go_named::{GoPricing, NamedError};
use crate::go_usage;
use crate::quota_lifecycle::CurrentGoSnapshot;
use crate::session::{NativeCatalogRead, NativeCommandScope, Registry};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoNativeChoiceStatus {
    Unsupported,
    SourceUnavailable,
    Unapproved,
    AwaitingMeasurement,
    /// Есть свежий именованный замер подтверждённой пары. Оплата и запуск не проверялись.
    Measured,
    /// Цена модели известна и равна нулю. Замер платных окон для выбора не нужен.
    KnownFree,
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
    /// Согласие на Авто для собственных чатов. Без этого поля доступ закрыт.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner_auto_allowed: bool,
    /// Ссылка для сверки выбора. Не даёт права запустить профиль.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Сохраняем прежнюю ревизию платного выбора. Бесплатная ревизия закрепляет
/// класс цены и точную модель, чтобы подорожание потребовало нового выбора.
pub(super) fn revision(request: Uuid, epoch: Uuid, pricing: GoPricing, model: &str) -> String {
    let mut hash = Sha256::new();
    match pricing {
        GoPricing::Paid => hash.update(b"canterlot:go-native-choice:v1:"),
        GoPricing::Free => hash.update(b"canterlot:go-native-choice:known-free:v1:"),
    }
    hash.update(request.as_bytes());
    hash.update(epoch.as_bytes());
    if pricing == GoPricing::Free {
        hash.update(model.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(hash.finalize())
}

enum Pairing {
    Blocked(GoNativeChoiceStatus),
    Approved {
        request: Uuid,
        measured_epoch: Option<Uuid>,
        free_epoch: Option<Uuid>,
    },
}

impl Pairing {
    async fn choice(
        &self,
        conn: &mut PgConnection,
        registry: &Registry,
        owner: Uuid,
        model: &str,
    ) -> Result<(GoNativeChoiceStatus, Option<String>), sqlx::Error> {
        use GoNativeChoiceStatus::*;
        let (request, measured_epoch, free_epoch) = match *self {
            Self::Approved {
                request,
                measured_epoch,
                free_epoch,
            } => (request, measured_epoch, free_epoch),
            Self::Blocked(status) => return Ok((status, None)),
        };
        let pricing = registry
            .named_authority()
            .resolve_price(conn, owner, model)
            .await;
        Ok(match pricing {
            Ok(GoPricing::Free) => match free_epoch {
                Some(epoch) => (
                    KnownFree,
                    Some(revision(request, epoch, GoPricing::Free, model)),
                ),
                None => (SourceUnavailable, None),
            },
            Err(NamedError::Db(error)) => return Err(error),
            _ => match measured_epoch {
                Some(epoch) => (
                    Measured,
                    Some(revision(request, epoch, GoPricing::Paid, model)),
                ),
                None => (AwaitingMeasurement, None),
            },
        })
    }
}

async fn pairing(
    conn: &mut PgConnection,
    registry: &Registry,
    scope: Scope,
    live: &NativeCatalogRead,
    entry: &GoNativeCatalogEntry,
    reading: Option<&CurrentGoSnapshot>,
) -> Result<Pairing, sqlx::Error> {
    use GoNativeChoiceStatus::*;
    if !live.sources.iter().any(|source| {
        source.account == entry.usage_source && source.source_state == SourceState::Ready
    }) {
        return Ok(Pairing::Blocked(SourceUnavailable));
    }
    let Some((binding, receipt)) = approved_pair_in_tx(conn, registry, scope, &entry.profile_name)
        .await
        .map_err(|ApprovalError::Db(error)| error)?
    else {
        return Ok(Pairing::Blocked(Unapproved));
    };
    let account = &entry.usage_source;
    let verified = verified_activation_in_tx(conn, registry, scope, account).await?;
    let measured_epoch = match verified {
        Some((epoch, _)) if named_reading(conn, &binding, &receipt, reading).await? => Some(epoch),
        _ => None,
    };
    let free_epoch = if let Some((epoch, _)) = verified
        && go_usage::has_unique_poll_declaration_in_tx(conn, scope.owner, account, scope.machine)
            .await?
    {
        Some(epoch)
    } else {
        None
    };
    Ok(Pairing::Approved {
        request: receipt.request_id,
        measured_epoch,
        free_epoch,
    })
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

/// Факты живой машины для доверенного счёта вариантов выбора. Учитывают
/// ровно те же условия, при которых обзор выбирает машину: соединение,
/// проверенный снимок каталога, воплощение и действующая учётная запись.
pub(crate) struct ChoiceMachineFacts {
    pub(crate) connection: Option<Uuid>,
    pub(crate) catalog: Option<NativeCatalogRead>,
    pub(crate) supported: bool,
    pub(crate) start_data: Option<Uuid>,
    pub(crate) credential_eligible: bool,
}

pub(crate) async fn machine_choice_facts_in_tx(
    conn: &mut PgConnection,
    registry: &Registry,
    owner: Uuid,
    restore: Uuid,
    machine_id: Uuid,
) -> Result<ChoiceMachineFacts, sqlx::Error> {
    let Some(control) = registry.connection_id(machine_id) else {
        return Ok(ChoiceMachineFacts {
            connection: None,
            catalog: None,
            supported: false,
            start_data: None,
            credential_eligible: false,
        });
    };
    let Some(live) = registry.native_catalog_snapshot(owner, machine_id, control, restore) else {
        return Ok(ChoiceMachineFacts {
            connection: Some(control),
            catalog: None,
            supported: false,
            start_data: None,
            credential_eligible: false,
        });
    };
    let credential_eligible =
        match registry.control_credential_for_incarnation(machine_id, control, live.incarnation) {
            Some(credential) => {
                crate::machines::credential_active(conn, machine_id, &credential).await?
            }
            None => false,
        };
    let supported = registry
        .capabilities_for_connection(machine_id, control)
        .is_some_and(|caps| offers_data_incarnation(&caps));
    let command_scope = NativeCommandScope {
        owner,
        machine: machine_id,
        connection: control,
        restore,
        incarnation: live.incarnation,
        report_generation: live.report_generation,
    };
    let start_data = registry.go_native_start_data(command_scope);
    Ok(ChoiceMachineFacts {
        connection: Some(control),
        catalog: Some(live),
        supported,
        start_data,
        credential_eligible,
    })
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
        let facts = machine_choice_facts_in_tx(conn, registry, owner, restore, machine).await?;
        let (Some(control), Some(live), true) =
            (facts.connection, facts.catalog, facts.credential_eligible)
        else {
            continue;
        };
        let supported = facts.supported;
        let scope = Scope {
            owner,
            machine,
            control,
            restore,
        };
        let command_scope = NativeCommandScope {
            owner,
            machine,
            connection: control,
            restore,
            incarnation: live.incarnation,
            report_generation: live.report_generation,
        };
        let start_data = facts.start_data;
        let mut choices = Vec::new();
        for entry in &live.catalog.entries {
            // Отсутствующие и незавершённые профили не задают точной цели.
            if entry.models.is_empty() {
                continue;
            }
            let pair = if !supported {
                Pairing::Blocked(GoNativeChoiceStatus::Unsupported)
            } else if start_data.is_none() {
                Pairing::Blocked(GoNativeChoiceStatus::SourceUnavailable)
            } else {
                pairing(
                    conn,
                    registry,
                    scope,
                    &live,
                    entry,
                    readings.get(&entry.usage_source),
                )
                .await?
            };
            let owner_auto_allowed = match &pair {
                Pairing::Approved { request, .. } => {
                    super::authority::auto_grants(conn, owner, *request)
                        .await?
                        .is_some_and(|grants| grants.owner_auto_grant_id.is_some())
                }
                Pairing::Blocked(_) => false,
            };
            for model in &entry.models {
                let (status, revision) = pair.choice(conn, registry, owner, &model.model).await?;
                for effort in &model.efforts {
                    choices.push(GoNativeChoice {
                        label: entry.usage_source.clone(),
                        machine_id: machine,
                        harness: entry.harness.clone(),
                        model: model.model.clone(),
                        effort: effort.clone(),
                        status,
                        owner_auto_allowed,
                        revision: revision.clone(),
                    });
                }
            }
        }
        // Замена отчёта во время SQL-проверок отменяет весь список этой машины.
        if registry
            .native_catalog_snapshot(owner, machine, control, restore)
            .is_some_and(|after| {
                live.incarnation == after.incarnation
                    && live.report_generation == after.report_generation
            })
        {
            if start_data.is_some() && registry.go_native_start_data(command_scope) != start_data {
                for choice in &mut choices {
                    if choice.revision.is_some() {
                        choice.status = GoNativeChoiceStatus::SourceUnavailable;
                        choice.revision = None;
                    }
                }
            }
            result.extend(choices);
        }
    }
    Ok(result)
}
