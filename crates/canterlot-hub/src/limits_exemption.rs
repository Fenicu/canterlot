//! Модель следующей доставки и освобождение от лимитов подписки харнесса.
//!
//! Чистый определитель `quota_identity` решает по снимку владельца, какую пару
//! подписка + учётная запись тратит следующая доставка. Модель вне подписки
//! освобождена от удержаний и резерва, известная привязка без свежих показаний
//! остаётся связанной, а конфликт не считается освобождением. Старые вызовы
//! сохранены для совместимости, но читают тот же снимок и тот же резолвер.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::quota_identity::{
    BindingIdentity, ModelEvidence, QuotaIdentity, QuotaPair, QuotaSnapshot, ReadingState,
    ResolveQuery, resolve, resolve_batch,
};
use crate::quota_snapshot::{load_snapshot_guarded_in_tx, snapshot_still_current_in_tx};

/// Состояние следующей доставки: по нему решается, применять ли правило лимита.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextDelivery {
    /// Харнесс разговора (для запуска — исполнитель).
    pub harness: String,
    /// Модель следующего запуска или ввода: ожидающая смена главнее подтверждённой.
    pub model: String,
    /// Учётная запись харнесса на машине разговора.
    pub account: String,
    /// Модель заведомо вне подписки харнесса: точный id каталога, реестр даёт `None`.
    pub exempt: bool,
}

/// Полный результат резолвера для следующей доставки разговора.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDelivery {
    pub harness: String,
    pub model: String,
    pub account: String,
    pub pending: bool,
    pub identity: QuotaIdentity,
}

impl ResolvedDelivery {
    pub fn exempt(&self) -> bool {
        matches!(self.identity, QuotaIdentity::Outside { .. })
    }

    pub fn conflict(&self) -> bool {
        matches!(self.identity, QuotaIdentity::Conflict { .. })
    }

    pub fn legacy_unknown(&self) -> bool {
        matches!(self.identity, QuotaIdentity::LegacyUnknown { .. })
    }

    pub fn pair(&self) -> Option<&QuotaPair> {
        self.identity.pair()
    }

    pub fn binding(&self) -> Option<&BindingIdentity> {
        self.identity.binding_identity()
    }

    pub fn readings(&self) -> Option<ReadingState> {
        match &self.identity {
            QuotaIdentity::Subscription { readings, .. } => Some(*readings),
            _ => None,
        }
    }

    pub fn evidence(&self) -> ModelEvidence {
        self.identity.evidence()
    }

    fn legacy(harness: &str, model: &str, account: &str, pending: bool) -> Self {
        Self {
            harness: harness.to_owned(),
            model: model.to_owned(),
            account: account.to_owned(),
            pending,
            identity: QuotaIdentity::LegacyUnknown {
                reason: crate::quota_identity::LegacyReason::LegacyModelId,
                evidence: ModelEvidence::Legacy,
            },
        }
    }

    fn next(&self) -> NextDelivery {
        NextDelivery {
            harness: self.harness.clone(),
            model: self.model.clone(),
            account: self.account.clone(),
            exempt: self.exempt(),
        }
    }
}

/// Модель следующей доставки из действующей и ожидающей: пустая ожидающая не считается.
pub fn next_model<'a>(current: &'a str, pending: Option<&'a Value>) -> &'a str {
    pending
        .and_then(|pending| pending.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or(current)
}

fn pending_of(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(|pending| pending.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
}

fn account_of(snapshot: &QuotaSnapshot, machine_id: Uuid, harness: &str) -> String {
    snapshot
        .harness(machine_id, harness)
        .filter(|row| canterlot_proto::limits::valid_account(&row.account))
        .map(|row| row.account.clone())
        .unwrap_or_else(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned())
}

fn evidence_for(
    snapshot: &QuotaSnapshot,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    pending: bool,
) -> ModelEvidence {
    if !pending {
        return ModelEvidence::Confirmed;
    }
    let listed = snapshot
        .harness(machine_id, harness)
        .is_some_and(|row| row.lists_model(model));
    ModelEvidence::from_delivery(false, listed)
}

/// Доказательство модели для модели отправленной команды: подтверждённая модель
/// не требует каталога, ожидающая — требует листинга в снимке.
pub fn model_evidence(
    snapshot: &QuotaSnapshot,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    pending: bool,
) -> ModelEvidence {
    evidence_for(snapshot, machine_id, harness, model, pending)
}

/// Разрешение конкретной модели команды по готовому снимку.
pub fn resolve_command_from_snapshot(
    snapshot: &QuotaSnapshot,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    pending: bool,
) -> ResolvedDelivery {
    let evidence = evidence_for(snapshot, machine_id, harness, model, pending);
    let identities = resolve_batch(
        snapshot,
        &[ResolveQuery {
            owner_id,
            machine_id,
            harness,
            model,
            evidence,
        }],
    );
    let identity = identities
        .into_iter()
        .next()
        .unwrap_or(QuotaIdentity::LegacyUnknown {
            reason: crate::quota_identity::LegacyReason::UnknownHarness,
            evidence,
        });
    let mut account = account_of(snapshot, machine_id, harness);
    if let Some(pair) = identity.pair() {
        account = pair.account.clone();
    }
    ResolvedDelivery {
        harness: harness.to_owned(),
        model: model.to_owned(),
        account,
        pending,
        identity,
    }
}

fn resolve_delivery_from_snapshot(
    snapshot: &QuotaSnapshot,
    machine_id: Uuid,
    harness: &str,
    current: &str,
    pending: Option<&Value>,
) -> ResolvedDelivery {
    let pending_model = pending_of(pending);
    let model = pending_model.unwrap_or(current).to_owned();
    let pending = pending_model.is_some();
    let evidence = evidence_for(snapshot, machine_id, harness, &model, pending);
    let identities = resolve_batch(
        snapshot,
        &[ResolveQuery {
            owner_id: snapshot.owner_id,
            machine_id,
            harness,
            model: &model,
            evidence,
        }],
    );
    let identity = identities
        .into_iter()
        .next()
        .unwrap_or(QuotaIdentity::LegacyUnknown {
            reason: crate::quota_identity::LegacyReason::UnknownHarness,
            evidence,
        });
    let mut account = account_of(snapshot, machine_id, harness);
    if let Some(pair) = identity.pair() {
        account = pair.account.clone();
    }
    ResolvedDelivery {
        harness: harness.to_owned(),
        model,
        account,
        pending,
        identity,
    }
}

fn confirmed_delivery_from_snapshot(
    snapshot: &QuotaSnapshot,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> ResolvedDelivery {
    let evidence = ModelEvidence::Confirmed;
    let identities = resolve_batch(
        snapshot,
        &[ResolveQuery {
            owner_id: snapshot.owner_id,
            machine_id,
            harness,
            model,
            evidence,
        }],
    );
    let identity = identities
        .into_iter()
        .next()
        .unwrap_or(QuotaIdentity::LegacyUnknown {
            reason: crate::quota_identity::LegacyReason::UnknownHarness,
            evidence,
        });
    let mut account = account_of(snapshot, machine_id, harness);
    if let Some(pair) = identity.pair() {
        account = pair.account.clone();
    }
    ResolvedDelivery {
        harness: harness.to_owned(),
        model: model.to_owned(),
        account,
        pending: false,
        identity,
    }
}

async fn guarded_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<QuotaSnapshot, sqlx::Error> {
    for _ in 0..6 {
        if let Some(snapshot) = load_snapshot_guarded_in_tx(&mut *conn, owner_id).await? {
            return Ok(snapshot);
        }
    }
    Err(sqlx::Error::Protocol(
        "quota snapshot changed while reading".into(),
    ))
}

/// Модель с именем провайдера там, где их несколько: голый id не доказывает провайдера.
fn qualified(harness: &str, model: &str) -> bool {
    if !matches!(
        canterlot_proto::harness::provider_of(harness),
        Some("opencode" | "pi")
    ) {
        return true;
    }
    model
        .split_once('/')
        .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
}

/// Точный id каталога без подписки харнесса. `listed` — id нашёлся в каталоге машины;
/// для совместимости старых вызовов подтверждённая модель вне каталога здесь не считается
/// освобождённой. Новые пути читают снимок и доказательство модели через `resolve`.
pub fn exempt(harness: &str, model: &str, listed: bool) -> bool {
    if !listed
        || model.is_empty()
        || !qualified(harness, model)
        || canterlot_proto::harness::provider_of(harness).is_none()
    {
        return false;
    }
    let owner = Uuid::from_u128(1);
    let machine = Uuid::from_u128(2);
    let mut snapshot = QuotaSnapshot {
        owner_id: owner,
        ..Default::default()
    };
    snapshot.machines.insert(
        machine,
        crate::quota_identity::SnapshotMachine {
            id: machine,
            name: "synthetic".into(),
        },
    );
    snapshot.harnesses.insert(
        (machine, harness.to_owned()),
        crate::quota_identity::SnapshotHarness {
            machine_id: machine,
            harness: harness.to_owned(),
            provider: canterlot_proto::harness::provider_of(harness)
                .unwrap_or_default()
                .to_owned(),
            account: canterlot_proto::limits::OWNER_ACCOUNT.to_owned(),
            models: vec![model.to_owned()],
        },
    );
    let resolved = resolve(
        &snapshot,
        &ResolveQuery {
            owner_id: owner,
            machine_id: machine,
            harness,
            model,
            evidence: ModelEvidence::PendingListed,
        },
    );
    matches!(resolved, QuotaIdentity::Outside { .. })
}

async fn conversation_rows(
    conn: &mut PgConnection,
    conversation_ids: &[Uuid],
) -> Result<Vec<(Uuid, Uuid, Uuid, String, String, Option<Value>)>, sqlx::Error> {
    if conversation_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "select c.id, c.owner_id, c.machine_id, c.harness, c.model, c.pending_settings
           from conversations c where c.id = any($1) order by c.id",
    )
    .bind(conversation_ids)
    .fetch_all(&mut *conn)
    .await
}

/// Следующая доставка разговора по уже загруженному снимку владельца. Чистое чтение:
/// вызывающий держит очередь, если решение должно быть устойчивым к смене настроек.
pub async fn resolve_next_for_snapshot_in_tx(
    conn: &mut PgConnection,
    snapshot: &QuotaSnapshot,
    conversation_id: Uuid,
) -> Result<Option<ResolvedDelivery>, sqlx::Error> {
    let id = conversation_id;
    let row: Option<(Uuid, Uuid, Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select c.id, c.owner_id, c.machine_id, c.harness, c.model, c.pending_settings
           from conversations c where c.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, owner, machine_id, harness, current, pending)) = row else {
        return Ok(None);
    };
    if owner != snapshot.owner_id {
        let evidence = ModelEvidence::Confirmed;
        return Ok(Some(ResolvedDelivery {
            harness: harness.clone(),
            model: current,
            account: crate::model::owner_account(),
            pending: false,
            identity: QuotaIdentity::Conflict {
                reason: crate::quota_identity::ConflictReason::ForeignOwner,
                identity: None,
                evidence,
            },
        }));
    }
    Ok(Some(resolve_delivery_from_snapshot(
        snapshot,
        machine_id,
        &harness,
        &current,
        pending.as_ref(),
    )))
}

/// Подтверждённая модель хода по готовому снимку: ожидающая смена её не меняет.
pub async fn resolve_confirmed_for_snapshot_in_tx(
    conn: &mut PgConnection,
    snapshot: &QuotaSnapshot,
    conversation_id: Uuid,
) -> Result<Option<ResolvedDelivery>, sqlx::Error> {
    let id = conversation_id;
    let row: Option<(Uuid, Uuid, Uuid, String, String)> = sqlx::query_as(
        "select c.id, c.owner_id, c.machine_id, c.harness, c.model
           from conversations c where c.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, owner, machine_id, harness, model)) = row else {
        return Ok(None);
    };
    if owner != snapshot.owner_id {
        return Ok(Some(ResolvedDelivery {
            harness,
            model,
            account: crate::model::owner_account(),
            pending: false,
            identity: QuotaIdentity::Conflict {
                reason: crate::quota_identity::ConflictReason::ForeignOwner,
                identity: None,
                evidence: ModelEvidence::Confirmed,
            },
        }));
    }
    Ok(Some(confirmed_delivery_from_snapshot(
        snapshot, machine_id, &harness, &model,
    )))
}

/// Пакетное разрешение разговоров одного владельца по одному снимку.
pub async fn resolve_conversations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_ids: &[Uuid],
) -> Result<HashMap<Uuid, ResolvedDelivery>, sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select c.id, c.owner_id, c.machine_id, c.harness, c.model, c.pending_settings
               from conversations c
              where c.owner_id = $1 and c.id = any($2) order by c.id",
    )
    .bind(owner_id)
    .bind(conversation_ids)
    .fetch_all(&mut *conn)
    .await?;
    let snapshot = guarded_snapshot(&mut *conn, owner_id).await?;
    let mut out = HashMap::with_capacity(rows.len());
    for (id, _, machine_id, harness, current, pending) in rows {
        out.insert(
            id,
            resolve_delivery_from_snapshot(
                &snapshot,
                machine_id,
                &harness,
                &current,
                pending.as_ref(),
            ),
        );
    }
    Ok(out)
}

/// Все разговоры владельца, разрешённые одним снимком и одним пакетным вызовом.
pub async fn resolve_owner_conversations_with_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
) -> Result<HashMap<Uuid, ResolvedDelivery>, sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, Uuid, String, String, Option<Value>)> = sqlx::query_as(
        "select c.id, c.owner_id, c.machine_id, c.harness, c.model, c.pending_settings
           from conversations c where c.owner_id = $1 order by c.id",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let models: Vec<String> = rows
        .iter()
        .map(|(_, _, _, _, current, pending)| {
            pending_of(pending.as_ref()).unwrap_or(current).to_owned()
        })
        .collect();
    let evidence: Vec<ModelEvidence> = rows
        .iter()
        .zip(models.iter())
        .map(|((_, _, machine_id, harness, _, pending), model)| {
            evidence_for(
                snapshot,
                *machine_id,
                harness,
                model,
                pending_of(pending.as_ref()).is_some(),
            )
        })
        .collect();
    let queries: Vec<ResolveQuery<'_>> = rows
        .iter()
        .zip(models.iter())
        .zip(evidence.iter())
        .map(
            |(((_, _, machine_id, harness, _, _), model), evidence)| ResolveQuery {
                owner_id,
                machine_id: *machine_id,
                harness,
                model,
                evidence: *evidence,
            },
        )
        .collect();
    let identities = resolve_batch(snapshot, &queries);
    let mut out = HashMap::with_capacity(rows.len());
    for (((id, _, machine_id, harness, _, pending), model), identity) in
        rows.into_iter().zip(models).zip(identities)
    {
        let mut account = account_of(snapshot, machine_id, &harness);
        if let Some(pair) = identity.pair() {
            account = pair.account.clone();
        }
        out.insert(
            id,
            ResolvedDelivery {
                harness,
                model,
                account,
                pending: pending_of(pending.as_ref()).is_some(),
                identity,
            },
        );
    }
    Ok(out)
}

/// То же с чтением когерентного снимка владельца.
pub async fn resolve_owner_conversations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<HashMap<Uuid, ResolvedDelivery>, sqlx::Error> {
    let snapshot = guarded_snapshot(&mut *conn, owner_id).await?;
    resolve_owner_conversations_with_snapshot(&mut *conn, owner_id, &snapshot).await
}

async fn resolve_delivery_for_ids(
    conn: &mut PgConnection,
    conversation_ids: &[Uuid],
    confirmed: bool,
) -> Result<HashMap<Uuid, NextDelivery>, sqlx::Error> {
    if conversation_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = conversation_rows(&mut *conn, conversation_ids).await?;
    let mut by_owner: BTreeMap<Uuid, Vec<(Uuid, Uuid, Uuid, String, String, Option<Value>)>> =
        BTreeMap::new();
    for (id, owner, machine_id, harness, current, pending) in rows {
        by_owner
            .entry(owner)
            .or_default()
            .push((id, owner, machine_id, harness, current, pending));
    }
    let mut out = HashMap::new();
    for (owner, rows) in by_owner {
        let snapshot = guarded_snapshot(&mut *conn, owner).await?;
        for (id, _, machine_id, harness, current, pending) in rows {
            let resolved = if confirmed {
                confirmed_delivery_from_snapshot(&snapshot, machine_id, &harness, &current)
            } else {
                resolve_delivery_from_snapshot(
                    &snapshot,
                    machine_id,
                    &harness,
                    &current,
                    pending.as_ref(),
                )
            };
            out.insert(id, resolved.next());
        }
    }
    Ok(out)
}

/// Следующая доставка разговора. Читает без замков: вызывающий уже держит очередь, если
/// решение должно быть устойчивым к смене настроек.
pub async fn next_delivery_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NextDelivery>, sqlx::Error> {
    let mut deliveries = resolve_delivery_for_ids(&mut *conn, &[conversation_id], false).await?;
    Ok(deliveries.remove(&conversation_id))
}

/// Следующая доставка с полным результатом резолвера.
pub async fn next_resolved_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<ResolvedDelivery>, sqlx::Error> {
    let row = conversation_rows(&mut *conn, &[conversation_id]).await?;
    let Some((_, owner, machine_id, harness, current, pending)) = row.into_iter().next() else {
        return Ok(None);
    };
    let snapshot = guarded_snapshot(&mut *conn, owner).await?;
    Ok(Some(resolve_delivery_from_snapshot(
        &snapshot,
        machine_id,
        &harness,
        &current,
        pending.as_ref(),
    )))
}

/// Модель, на которой шёл ход, сообщивший факт или показание: ожидающая смена его не
/// меняет. Факт судится по ней, а не по модели следующей доставки.
pub async fn confirmed_delivery_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NextDelivery>, sqlx::Error> {
    let mut deliveries = resolve_delivery_for_ids(&mut *conn, &[conversation_id], true).await?;
    Ok(deliveries.remove(&conversation_id))
}

/// Подтверждённая доставка с полным результатом резолвера.
pub async fn confirmed_resolved_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<ResolvedDelivery>, sqlx::Error> {
    let row = conversation_rows(&mut *conn, &[conversation_id]).await?;
    let Some((_, owner, machine_id, harness, current, _)) = row.into_iter().next() else {
        return Ok(None);
    };
    let snapshot = guarded_snapshot(&mut *conn, owner).await?;
    Ok(Some(confirmed_delivery_from_snapshot(
        &snapshot, machine_id, &harness, &current,
    )))
}

/// То же для набора разговоров одним снимком на владельца: планировщик обходит очереди пачкой.
pub async fn next_deliveries_in_tx(
    conn: &mut PgConnection,
    conversation_ids: &[Uuid],
) -> Result<HashMap<Uuid, NextDelivery>, sqlx::Error> {
    resolve_delivery_for_ids(&mut *conn, conversation_ids, false).await
}

/// Следующая доставка для ещё не созданного разговора: запуск расписания с явным
/// исполнителем или выбранной маршрутом моделью. Доказательство модели — каталог машины.
pub async fn launch_delivery_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> Result<NextDelivery, sqlx::Error> {
    let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
        .bind(machine_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(owner) = owner else {
        return Ok(
            ResolvedDelivery::legacy(harness, model, &crate::model::owner_account(), false).next(),
        );
    };
    resolve_launch_in_tx(
        &mut *conn,
        owner,
        machine_id,
        harness,
        model,
        ModelEvidence::PendingUnlisted,
    )
    .await
    .map(|delivery| delivery.next())
}

/// Запуск с явным доказательством модели: создание сессии и возобновление читают снимок
/// владельца, чтобы ручная привязка и метка машины действовали одинаково с выдачей.
pub async fn resolve_launch_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    requested_evidence: ModelEvidence,
) -> Result<ResolvedDelivery, sqlx::Error> {
    let snapshot = guarded_snapshot(&mut *conn, owner_id).await?;
    let pending = !matches!(requested_evidence, ModelEvidence::Confirmed);
    let delivery =
        resolve_command_from_snapshot(&snapshot, owner_id, machine_id, harness, model, pending);
    if !snapshot_still_current_in_tx(&mut *conn, &snapshot).await? {
        return Err(sqlx::Error::Protocol(
            "quota snapshot changed while reading".into(),
        ));
    }
    Ok(delivery)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exemption_needs_an_exact_model_of_the_catalog() {
        // Точный id каталога без подписки: OpenCode на API-ключе и Pi на домашней модели.
        assert!(exempt("opencode", "anthropic/claude-opus-4-8", true));
        assert!(exempt("pi", "home-gemma/27b", true));
        // Пустой и голый id, модель не из каталога — «неизвестно».
        assert!(!exempt("opencode", "", true));
        assert!(!exempt("pi", "gemma-27b", true));
        // Модель подписки остаётся под правилом харнесса.
        assert!(!exempt("opencode", "opencode-go/deepseek-v4.1-flash", true));
        assert!(!exempt("pi", "kimi-coding/k3", true));
        assert!(!exempt("claude_code", "claude-opus-5-5", true));
        assert!(!exempt("unknown", "anything/x", true));
    }

    #[test]
    fn pending_model_wins_unless_empty() {
        let pending = serde_json::json!({"model": "anthropic/claude-opus-4-8"});
        assert_eq!(
            next_model("opencode-go/x", Some(&pending)),
            "anthropic/claude-opus-4-8"
        );
        let empty = serde_json::json!({"model": ""});
        assert_eq!(next_model("opencode-go/x", Some(&empty)), "opencode-go/x");
        assert_eq!(next_model("opencode-go/x", None), "opencode-go/x");
    }
}
