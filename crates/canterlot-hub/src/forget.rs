//! Забыть удалённый разговор на машине: записи тредов Codex (`<home>-threads/<thread>.json`) и
//! квитанции команд разговора лежат у воркера, и без команды они копились бы вечно. Команда
//! `forget_conversation` — уровня машины: строки разговора исчезают в той же транзакции, поэтому
//! ни `conversation_id`, ни `execution_id` в ней нет; в `payload` лежат родные id тредов и id
//! исполнений разговора на этой машине (по ним воркер находит квитанции команд).
//!
//! Ставится только на необратимой точке: окончательное удаление разговора (корзина обратима).
//! Очередь команд та же, что у остальных машинных команд: пока машина не в сети, строка
//! ждёт `pending` и уходит при подключении. Машина без возможности `forget_conversation_v1`
//! не получает ничего: у неё записи и квитанции остаются, как и прежде. Отозванной машины
//! больше нет: команда для неё не ставится, а ждущие закрываются при отзыве.

use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::session::CAPABILITY_FORGET_CONVERSATION_V1;

/// Харнесс, чьи записи хранит воркер. У остальных на машине нечего забывать.
const CODEX_HARNESS: &str = "codex";

/// Ставит машине команду забыть разговор: записи тредов Codex и квитанции его команд.
/// Зовётся до удаления строк разговора, в транзакции удаления: откат удаления откатывает и
/// команду. Возвращает, поставлена ли она.
pub async fn enqueue_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, sqlx::Error> {
    // Возможность берётся из последнего рукопожатия машины: она переживает отключение, и
    // команда, поставленная офлайн-машине, дождётся её подключения.
    let capable: bool = sqlx::query_scalar(
        "select exists(
            select 1 from machines m
             where m.id = $1 and $2 = any(m.capabilities)
               and not (exists(select 1 from machine_credentials c where c.machine_id = m.id)
                        and not exists(select 1 from machine_credentials c
                                        where c.machine_id = m.id and c.revoked_at is null)))",
    )
    .bind(machine_id)
    .bind(CAPABILITY_FORGET_CONVERSATION_V1)
    .fetch_one(&mut *conn)
    .await?;
    if !capable {
        return Ok(false);
    }
    let harness: Option<String> =
        sqlx::query_scalar("select harness from conversations where id = $1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let thread_ids: Vec<String> = if harness.as_deref() == Some(CODEX_HARNESS) {
        sqlx::query_scalar(
            "select distinct native_conversation_id from executions
              where conversation_id = $1 and native_conversation_id is not null
                and native_conversation_id <> ''
              order by native_conversation_id",
        )
        .bind(conversation_id)
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    // Квитанции есть у команд любого харнесса, поэтому id исполнений собираются всегда.
    // Их немного: по одному на поколение разговора, в отличие от id команд.
    let execution_ids: Vec<String> = sqlx::query_scalar(
        "select id::text from executions where conversation_id = $1 order by generation",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    if thread_ids.is_empty() && execution_ids.is_empty() {
        return Ok(false);
    }
    sqlx::query(
        "insert into commands
            (id, machine_id, conversation_id, execution_id, execution_generation,
             kind, payload, delivery_state)
         values ($1, $2, null, null, null, 'forget_conversation', $3, 'pending')",
    )
    .bind(Uuid::now_v7())
    .bind(machine_id)
    .bind(json!({"thread_ids": thread_ids, "execution_ids": execution_ids}))
    .execute(&mut *conn)
    .await?;
    sqlx::query("select pg_notify('canterlot_outbox', $1)")
        .bind(machine_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(true)
}

/// Итог воркера. Закрывает только свою команду с тем же номером попытки; повтор, чужая машина
/// и закрытая команда игнорируются. Отказ файловой системы воркер сообщает как `failed`:
/// команда закрывается с этим итогом, а записи остаются до следующего удаления (повтора нет:
/// запись треда — служебный кэш, а не данные владельца).
pub async fn apply_forgotten_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    outcome: &str,
    removed: u32,
    skipped: u32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands
            set delivery_state = 'completed', completed_at = coalesce(completed_at, now()),
                result = $4, payload = '{}'::jsonb
          where id = $1 and machine_id = $2 and kind = 'forget_conversation'
            and dispatch_attempt = $3 and delivery_state <> 'completed'",
    )
    .bind(command_id)
    .bind(machine_id)
    .bind(dispatch_attempt)
    .bind(json!({"outcome": outcome, "removed": removed, "skipped": skipped}))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Машина отозвана: команды, которые она не получит, закрываются без итога.
pub async fn drop_for_machine_in_tx(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update commands
            set delivery_state = 'completed', completed_at = coalesce(completed_at, now()),
                result = $2, payload = '{}'::jsonb
          where machine_id = $1 and kind = 'forget_conversation'
            and delivery_state <> 'completed'",
    )
    .bind(machine_id)
    .bind(json!({"dropped": "machine_revoked"}))
    .execute(&mut *conn)
    .await?;
    Ok(())
}
