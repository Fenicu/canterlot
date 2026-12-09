//! Модель следующей доставки и освобождение от лимитов подписки харнесса.
//!
//! Разговор, чья следующая доставка идёт на точную модель каталога без подписки
//! (`subscription_of` даёт `None`), не держится лимитом харнесса: допуск, резерв,
//! «кранч», ожидание сброса и возобновление к нему не применяются. Пустой, голый или
//! пропавший из каталога id — «неизвестно», и действует обычное правило харнесса.
//!
//! Здесь только чтение: порядок блокировок не меняется. Решение об удержаниях
//! применяется под уже взятыми замками пары и очереди.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::subscription_registry;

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

/// Модель следующей доставки из действующей и ожидающей: пустая ожидающая не считается.
pub fn next_model<'a>(current: &'a str, pending: Option<&'a Value>) -> &'a str {
    pending
        .and_then(|pending| pending.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or(current)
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
/// он нужен только ожидающей смене: подтверждённую модель каталог уже проверил при
/// выборе, и её пропажа из карточки машины (фильтр каталога) доказательство не отменяет.
pub fn exempt(harness: &str, model: &str, listed: bool) -> bool {
    !model.is_empty()
        && listed
        && qualified(harness, model)
        && canterlot_proto::harness::provider_of(harness).is_some()
        && subscription_registry::subscription_of(harness, model).is_none()
}

/// Следующая доставка разговора. Читает без замков: вызывающий уже держит очередь, если
/// решение должно быть устойчивым к смене настроек.
pub async fn next_delivery_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NextDelivery>, sqlx::Error> {
    let mut deliveries = next_deliveries_in_tx(conn, &[conversation_id]).await?;
    Ok(deliveries.remove(&conversation_id))
}

/// Модель, на которой шёл ход, сообщивший факт или показание: ожидающая смена его не
/// меняет. Факт судится по ней, а не по модели следующей доставки.
pub async fn confirmed_delivery_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NextDelivery>, sqlx::Error> {
    let row: Option<(String, String, String, bool)> = sqlx::query_as(
        "select c.harness, c.model, coalesce(h.account,'owner'),
                exists(select 1 from jsonb_array_elements(coalesce(h.models,'[]'::jsonb)) m where m->>'id' = c.model)
           from conversations c
           left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
          where c.id = $1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(harness, model, account, listed)| {
        let exempt = exempt(&harness, &model, listed);
        NextDelivery {
            harness,
            model,
            account,
            exempt,
        }
    }))
}

/// То же для набора разговоров одним запросом: планировщик обходит очереди пачкой.
pub async fn next_deliveries_in_tx(
    conn: &mut PgConnection,
    conversation_ids: &[Uuid],
) -> Result<HashMap<Uuid, NextDelivery>, sqlx::Error> {
    if conversation_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(Uuid, String, Option<String>, String, bool, bool)> = sqlx::query_as(
        "select c.id, c.harness,
                coalesce(nullif(c.pending_settings->>'model',''), c.model) as model,
                coalesce(h.account,'owner') as account,
                nullif(c.pending_settings->>'model','') is not null as pending,
                exists(select 1 from jsonb_array_elements(coalesce(h.models,'[]'::jsonb)) m
                        where m->>'id' = nullif(c.pending_settings->>'model','')) as pending_listed
           from conversations c
           left join machine_harnesses h on h.machine_id=c.machine_id and h.harness=c.harness
          where c.id = any($1)",
    )
    .bind(conversation_ids)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, harness, model, account, pending, pending_listed)| {
            let model = model.unwrap_or_default();
            let exempt = exempt(&harness, &model, !pending || pending_listed);
            (
                id,
                NextDelivery {
                    harness,
                    model,
                    account,
                    exempt,
                },
            )
        })
        .collect())
}

/// Следующая доставка для ещё не созданного разговора: запуск расписания с явным
/// исполнителем или выбранной маршрутом моделью. Каталог машины — единственное
/// доказательство точного id.
pub async fn launch_delivery_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    harness: &str,
    model: &str,
) -> Result<NextDelivery, sqlx::Error> {
    let listed: bool = sqlx::query_scalar(
        "select exists(select 1 from jsonb_array_elements(h.models) m
                        where m->>'id' = $3)
           from machine_harnesses h
          where h.machine_id=$1 and h.harness=$2",
    )
    .bind(machine_id)
    .bind(harness)
    .bind(model)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(false);
    let account = crate::limits::harness_account(conn, machine_id, harness).await?;
    Ok(NextDelivery {
        harness: harness.to_owned(),
        model: model.to_owned(),
        account,
        exempt: exempt(harness, model, listed),
    })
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
