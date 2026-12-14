//! Загрузчик снимка общей квоты: один запрос-набор на владельца, без блокировок и
//! без записи. Чистый резолвер получает готовый снимок и одинаково обслуживает
//! маршрут, расписания, доставку и показ владельцу.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::quota_identity::{
    BindingKey, BindingOverride, BindingTarget, ProviderGroup, QuotaIdentity, QuotaPair,
    QuotaSnapshot, ReadingState, ResolveQuery, SnapshotHarness, SnapshotMachine, SourcePair,
    resolve_batch,
};
use crate::subscription_registry;

fn invalid() -> sqlx::Error {
    sqlx::Error::Protocol("invalid quota snapshot row".into())
}

fn add_source(snapshot: &mut QuotaSnapshot, pair: QuotaPair, machine_id: Uuid) {
    snapshot
        .sources
        .entry(pair.clone())
        .or_insert_with(|| SourcePair {
            pair,
            machines: BTreeSet::new(),
        })
        .machines
        .insert(machine_id);
}

/// Снимок владельца из текущих таблиц. Старые строки без новых таблиц читаются
/// как ревизия 0, поколение 0 и отсутствие ручных правил.
pub async fn load_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<QuotaSnapshot, sqlx::Error> {
    let state: Option<(i64, i64)> = sqlx::query_as(
        "select binding_revision, config_generation
           from quota_owner_state where owner_id=$1",
    )
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (binding_revision, config_generation) = state.unwrap_or((0, 0));
    let mut snapshot = QuotaSnapshot {
        owner_id,
        binding_revision,
        config_generation,
        ..Default::default()
    };

    let machines: Vec<(Uuid, String)> =
        sqlx::query_as("select id, name from machines where owner_id=$1 order by id")
            .bind(owner_id)
            .fetch_all(&mut *conn)
            .await?;
    for (id, name) in machines {
        snapshot.machines.insert(id, SnapshotMachine { id, name });
    }

    let harnesses: Vec<(Uuid, String, String, String, Value)> = sqlx::query_as(
        "select h.machine_id, h.harness, h.provider, h.account, h.models
           from machine_harnesses h join machines m on m.id=h.machine_id
          where m.owner_id=$1 order by h.machine_id, h.harness",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for (machine_id, harness, provider, account, models) in harnesses {
        let models: Vec<String> = models
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        // Физический источник: собственный провайдер харнесса из реестра и прежние
        // подписки без своего харнесса (Kimi у Pi), без расширения на новые правила.
        if subscription_registry::by_id(&provider).is_some()
            && canterlot_proto::limits::valid_account(&account)
        {
            let pair = QuotaPair::new(&provider, &account).map_err(|_| invalid())?;
            add_source(&mut snapshot, pair, machine_id);
        }
        for model in &models {
            if let Some(subscription) = subscription_registry::subscription_of(&harness, model)
                && !crate::limits::known_provider(subscription.id)
                && canterlot_proto::limits::valid_account(&account)
            {
                let pair = QuotaPair::new(subscription.id, &account).map_err(|_| invalid())?;
                add_source(&mut snapshot, pair, machine_id);
            }
        }
        snapshot.harnesses.insert(
            (machine_id, harness.clone()),
            SnapshotHarness {
                machine_id,
                harness,
                provider,
                account,
                models,
            },
        );
    }

    let readings: Vec<(String, String, bool)> = sqlx::query_as(
        "select provider, account,
                five_hour_observed_at is not null
             or weekly_observed_at is not null
             or monthly_observed_at is not null
             or weekly_fable_observed_at is not null
           from provider_limits",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (provider, account, observed) in readings {
        if subscription_registry::by_id(&provider).is_none()
            || !canterlot_proto::limits::valid_account(&account)
        {
            continue;
        }
        let pair = QuotaPair::new(&provider, &account).map_err(|_| invalid())?;
        // Показания чужого владельца с той же парой не принадлежат этому снимку:
        // таблица `provider_limits` общая, а снимок и его источники owner-scoped.
        if !snapshot.sources.contains_key(&pair) {
            continue;
        }
        snapshot.readings.insert(
            pair,
            if observed {
                ReadingState::Observed
            } else {
                ReadingState::Missing
            },
        );
    }

    #[derive(sqlx::FromRow)]
    struct OverrideRow {
        machine_id: Uuid,
        harness: String,
        group_kind: String,
        provider_group: String,
        target_kind: String,
        target_subscription: Option<String>,
        target_account: Option<String>,
        revision: i64,
    }
    let overrides: Vec<OverrideRow> = sqlx::query_as(
        "select machine_id, harness, group_kind, provider_group,
                target_kind, target_subscription, target_account, revision
           from quota_binding_overrides where owner_id=$1
          order by machine_id, harness, group_kind, provider_group",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for row in overrides {
        let group =
            ProviderGroup::parse(&row.group_kind, &row.provider_group).ok_or_else(invalid)?;
        let key = BindingKey::new(row.machine_id, &row.harness, group).map_err(|_| invalid())?;
        let target = match row.target_kind.as_str() {
            "pair" => {
                let subscription = row.target_subscription.ok_or_else(invalid)?;
                let account = row.target_account.ok_or_else(invalid)?;
                BindingTarget::Pair(QuotaPair::new(subscription, account).map_err(|_| invalid())?)
            }
            "outside" => BindingTarget::Outside,
            _ => return Err(invalid()),
        };
        if target.validate().is_err() {
            return Err(invalid());
        }
        snapshot.overrides.insert(
            key.clone(),
            BindingOverride {
                key,
                target,
                revision: row.revision,
            },
        );
    }

    let generations: Vec<(Uuid, String, String, String, i64)> = sqlx::query_as(
        "select machine_id, harness, group_kind, provider_group, generation
           from quota_binding_generations where owner_id=$1",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for (machine_id, harness, group_kind, provider_group, generation) in generations {
        let group = ProviderGroup::parse(&group_kind, &provider_group).ok_or_else(invalid)?;
        let key = BindingKey::new(machine_id, &harness, group).map_err(|_| invalid())?;
        snapshot.generations.insert(key, generation);
    }
    Ok(snapshot)
}

pub async fn load_snapshot(pool: &PgPool, owner_id: Uuid) -> Result<QuotaSnapshot, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    load_snapshot_in_tx(&mut conn, owner_id).await
}

/// Загрузить снимок один раз и разрешить пачку запросов владельца.
pub async fn resolve_batch_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    queries: &[ResolveQuery<'_>],
) -> Result<Vec<QuotaIdentity>, sqlx::Error> {
    let snapshot = load_snapshot_in_tx(conn, owner_id).await?;
    Ok(resolve_batch(&snapshot, queries))
}

/// Удобный вход для тестов и будущего показа владельцу: снимок целиком, без
/// кэширования и без записи.
pub async fn snapshot(pool: &PgPool, owner_id: Uuid) -> Result<QuotaSnapshot, sqlx::Error> {
    load_snapshot(pool, owner_id).await
}

/// Простые пары снимка для показа: владелец видит все пары своих машин.
pub fn source_pairs(snapshot: &QuotaSnapshot) -> BTreeMap<QuotaPair, &SourcePair> {
    snapshot
        .sources
        .iter()
        .map(|(pair, source)| (pair.clone(), source))
        .collect()
}
