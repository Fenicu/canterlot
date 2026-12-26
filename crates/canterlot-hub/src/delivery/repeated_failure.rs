//! Три одинаковых отказа хода подряд останавливают автоматическую выдачу.
//!
//! Правило живёт в хабе: он один знает исход каждого хода (`runs`) и держит паузы
//! очереди. Воркер только сообщает конец хода и категорию отказа. Для сравнения
//! у Codex берётся код со статусом, иначе категория и нормализованный текст: номер
//! обращения в тексте меняется, а отказ остаётся тем же.
//!
//! Временные отказы (`overloaded`, `server_error`) правило не трогает: их
//! продолжает `continuations`. Снимает паузу владелец — кнопкой «Продолжить» или
//! своим сообщением; агентский ввод сам её не снимает.

use canterlot_proto::worker::v1::RunEnd;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use uuid::Uuid;

use super::LockedQueue;
use crate::{
    blocks::ExecutionRef,
    events::{self, NewEvent, Scope},
    model::PauseReason,
};
use serde_json::json;

/// Сколько одинаковых отказов подряд останавливают очередь.
pub const LIMIT: usize = 3;

/// Подпись отказа для `runs.error_signature`: категория и нормализованный текст.
pub fn signature(category: &str, text: &str) -> String {
    let normalized = normalize_error_text(text);
    let mut hasher = Sha256::new();
    hasher.update(category.as_bytes());
    hasher.update(b"\n");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn is_identifier(token: &str) -> bool {
    // Меняющиеся номера обращений, идентификаторы запросов и отметки времени
    // состоят из цифр или несут их внутри. Слово без цифр содержит смысл отказа.
    token.chars().any(|ch| ch.is_ascii_digit())
}

fn is_http_status(token: &str) -> bool {
    token.len() == 3
        && token.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(token.parse::<u16>(), Ok(100..=599))
}

fn is_hex_run(token: &str) -> bool {
    token.len() >= 8 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_uuid(token: &str) -> bool {
    let groups: Vec<&str> = token.split('-').collect();
    groups.len() == 5
        && [8, 4, 4, 4, 12]
            .into_iter()
            .zip(&groups)
            .all(|(len, group)| {
                group.len() == len && group.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
}

fn is_uppercase_reference(token: &str) -> bool {
    let Some((prefix, suffix)) = token.split_once('-') else {
        return false;
    };
    (2..=6).contains(&prefix.len())
        && prefix.bytes().all(|byte| byte.is_ascii_uppercase())
        && !suffix.is_empty()
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
        && suffix.bytes().any(|byte| byte.is_ascii_digit())
}

fn is_marker(token: &str) -> bool {
    matches!(
        token,
        "reference"
            | "ref"
            | "request"
            | "req"
            | "request_id"
            | "request-id"
            | "req_id"
            | "req-id"
            | "trace"
            | "trace_id"
            | "trace-id"
            | "correlation"
            | "correlation_id"
            | "correlation-id"
            | "id"
            | "session"
            | "session_id"
            | "thread"
            | "thread_id"
            | "conversation"
            | "conversation_id"
    )
}

fn is_reference_value(token: &str) -> bool {
    if token.is_empty() || is_http_status(token) {
        return false;
    }
    // `error:401` — это про статус, а не про время: правую часть не трогаем.
    if let Some((_, right)) = token.rsplit_once(':')
        && is_http_status(right)
    {
        return false;
    }
    is_uuid(token)
        || is_hex_run(token)
        || is_uppercase_reference(token)
        || (token.chars().all(|ch| ch.is_ascii_digit()) && token.len() >= 4)
        || (is_identifier(token) && (token.contains('=') || token.contains(':')))
}

/// Текст без меняющихся номеров: нижний регистр, схлопнутые пробелы, значения
/// обращений, идентификаторы и отметки времени заменены на `<id>`. Код статуса
/// (`401`, `403`, `529`) остаётся числом: разные статусы — разные отказы.
pub fn normalize_error_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len().min(4096));
    let mut expects_value = false;
    for token in text.to_lowercase().split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        let edges = |ch: char| {
            matches!(
                ch,
                '(' | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | ';'
                    | ':'
                    | '.'
                    | '!'
                    | '?'
                    | '"'
                    | '\''
                    | '`'
            )
        };
        let body = token.trim_matches(edges);
        let prefix = &token[..token.len() - token.trim_start_matches(edges).len()];
        let suffix = &token[token.trim_end_matches(edges).len()..];
        if body.is_empty() {
            normalized.push_str(token);
            expects_value = false;
            continue;
        }
        if let Some((left, right)) = body.split_once('=')
            && is_marker(left)
            && !right.is_empty()
        {
            normalized.push_str(prefix);
            normalized.push_str(left);
            normalized.push_str("=<id>");
            normalized.push_str(suffix);
            expects_value = false;
            continue;
        }
        if let Some((left, right)) = body.split_once(':')
            && is_marker(left)
            && !right.is_empty()
        {
            normalized.push_str(prefix);
            normalized.push_str(left);
            normalized.push_str(":<id>");
            normalized.push_str(suffix);
            expects_value = false;
            continue;
        }
        if expects_value || is_reference_value(body) {
            normalized.push_str(prefix);
            normalized.push_str("<id>");
            normalized.push_str(suffix);
            expects_value = false;
        } else {
            normalized.push_str(token);
            // Значение идёт за явной меткой (`Reference:`, `request=`, `id:`), а не
            // за обычным словом «request»: иначе «request failed» и «request
            // rejected» стали бы одним отказом.
            expects_value = is_marker(body) && (suffix.contains(':') || suffix.contains('='));
        }
        if normalized.len() > 4096 {
            break;
        }
    }
    normalized
}

async fn lock_queue(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<LockedQueue, sqlx::Error> {
    sqlx::query_as("select * from queue_state where conversation_id = $1 for update")
        .bind(conversation_id)
        .fetch_one(conn)
        .await
}

fn has_failure(queue: &LockedQueue) -> bool {
    queue
        .pause_reasons
        .0
        .contains(&PauseReason::RepeatedFailure)
}

/// Исходы входа и подписки: после них обычное сообщение владельца само поднимает
/// исполнение. Это единственные терминальные отказы, для которых так делается.
const ACCOUNT_STOP_OUTCOMES: [&str; 5] = [
    "auth_required",
    "provider_go_access",
    "provider_region",
    "provider_account_disabled",
    "provider_billing",
];

pub(crate) fn is_account_stop(outcome: &str) -> bool {
    ACCOUNT_STOP_OUTCOMES.contains(&outcome)
}

/// Серия начинается заново: новый запуск, откат, решение владельца.
pub(crate) async fn reset_streak_in_tx(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
) -> Result<(), sqlx::Error> {
    if queue.failure_signature.is_none()
        && queue.failure_count == 0
        && queue.failure_run_command.is_none()
        && queue.failure_finish_count == 0
        && queue.failure_finish_ms == 0
    {
        return Ok(());
    }
    sqlx::query(
        "update queue_state set failure_signature=null, failure_count=0,
                failure_run_command=null, failure_finish_count=0, failure_finish_ms=0
         where conversation_id=$1",
    )
    .bind(queue.conversation_id)
    .execute(&mut *conn)
    .await?;
    queue.failure_signature = None;
    queue.failure_count = 0;
    queue.failure_run_command = None;
    queue.failure_finish_count = 0;
    queue.failure_finish_ms = 0;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn store_streak_in_tx(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    signature: Option<String>,
    count: i32,
    run_command: Uuid,
    finish_count: i32,
    finish_ms: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update queue_state set failure_signature=$2, failure_count=$3,
                failure_run_command=$4, failure_finish_count=$5, failure_finish_ms=$6
         where conversation_id=$1",
    )
    .bind(queue.conversation_id)
    .bind(&signature)
    .bind(count)
    .bind(run_command)
    .bind(finish_count)
    .bind(finish_ms)
    .execute(&mut *conn)
    .await?;
    queue.failure_signature = signature;
    queue.failure_count = count;
    queue.failure_run_command = Some(run_command);
    queue.failure_finish_count = finish_count;
    queue.failure_finish_ms = finish_ms;
    Ok(())
}

// Старый воркер задавал категорию по типу сервера, а для соединения
// и исчерпанных попыток брал её из статуса. В частности, 529 у внутренней
// ошибки оставался server_error. Другие формулировки ничего не доказывают.
fn legacy_codex_matches(category: &str, text: &str) -> bool {
    let (title, status) = match text.split_once(" (HTTP ") {
        None => (text, None),
        Some((title, tail)) => {
            let Some(status) = tail.strip_suffix(')').filter(|s| is_http_status(s)) else {
                return false;
            };
            (title, status.parse::<u16>().ok())
        }
    };
    let expected = match title {
        "Сервер перегружен" if status.is_none_or(|s| s >= 500) => "overloaded",
        "Внутренняя ошибка сервера" if status.is_none_or(|s| s >= 500) => {
            "server_error"
        }
        "Ошибка соединения" | "Слишком много неудачных попыток" => {
            match status {
                Some(529) => "overloaded",
                Some(500..=599) => "server_error",
                Some(401 | 403) => "authentication_failed",
                Some(402) => "billing_error",
                Some(429) => "rate_limit",
                _ => "",
            }
        }
        "Некорректный запрос" => "invalid_request",
        "Исчерпан бюджет шлюза Codex" => match status {
            Some(401 | 403) => "authentication_failed",
            Some(402) => "billing_error",
            Some(429) => "rate_limit",
            _ => "",
        },
        "Модель не найдена" if status.is_none() => "",
        "Codex требует входа: выполните codex login на машине" if status.is_none() => {
            "authentication_failed"
        }
        "Исчерпан лимит Codex" | "Codex ограничил частоту запросов" if status.is_none() => {
            "rate_limit"
        }
        _ => return false,
    };
    category == expected
}

/// Одно решение для записи хода, очереди и планировщика, в том числе
/// когда следующий самостоятельный ход приписан той же команде.
#[derive(Default)]
pub(crate) struct Failure {
    pub category: String,
    pub signature: Option<String>,
    pub transport: bool,
}

impl Failure {
    pub fn classify(codex: bool, category: &str, text: &str, summary: &str) -> Self {
        if codex {
            if !summary.is_empty() {
                let Some(d) = canterlot_proto::codex_failure::Diagnosis::parse(summary) else {
                    return Self::default();
                };
                if d.category != category || d.code == "other" {
                    return Self::default();
                }
                return Self {
                    category: category.into(),
                    signature: Some(signature(summary, "")),
                    transport: category == "transport_error",
                };
            }
            if !legacy_codex_matches(category, text) {
                return Self::default();
            }
        }
        Self {
            category: category.into(),
            transport: false,
            signature: (!category.is_empty() || !text.trim().is_empty())
                .then(|| signature(category, text)),
        }
    }
}

/// Очередь не поднимается сама после отказов входа и подписки: владельцу нужно
/// отправить сообщение. Ответ — `true`, если последнее исполнение кончилось одним
/// из этих отказов, живого исполнения нет и разговор не боковой.
pub async fn account_stop_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let side: Option<bool> =
        sqlx::query_scalar("select side_of is not null from conversations where id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if side != Some(false) {
        return Ok(false);
    }
    let latest: Option<(String, Option<String>)> = sqlx::query_as(
        "select state, outcome from executions
          where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, outcome)) = latest else {
        return Ok(false);
    };
    if state != "failed" || !outcome.as_deref().is_some_and(is_account_stop) {
        return Ok(false);
    }
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from executions
                        where conversation_id=$1 and state not in ('stopped','failed'))",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(!live)
}

async fn save(
    conn: &mut PgConnection,
    queue: &mut LockedQueue,
    execution_id: Option<Uuid>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let slot = queue.slot()?;
    queue
        .save(conn, &slot, execution_id, correlation_id)
        .await?;
    let kind = if queue.pause_reasons.0.is_empty() {
        "queue_resumed"
    } else {
        "queue_paused"
    };
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: queue.conversation_id,
            },
            kind,
            conversation_id: Some(queue.conversation_id),
            execution_id,
            payload: json!({"pause_reasons": queue.pause_reasons.0}),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// Конец хода. Поздний конец старого хода не трогает серию: хвост разговора уже
/// другой. Удачный последний ход (в том числе приписанный) снимает паузу и
/// начинает серию заново; отказ с той же подписью продолжает её.
///
/// Зовётся приёмом журнала, когда очередь разговора уже заперта этой транзакцией.
pub(crate) async fn on_turn_end_in_tx(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    input_command_id: Uuid,
    end: i32,
    failure: Failure,
    machine_time_ms: i64,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Боковой чат живёт по своим правилам: его очередь поднимает вопрос владельца,
    // а не эта пауза.
    let side: Option<bool> =
        sqlx::query_scalar("select side_of is not null from conversations where id=$1")
            .bind(run.conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if side != Some(false) {
        return Ok(());
    }
    let mut queue = lock_queue(conn, run.conversation_id).await?;
    let current_generation: i64 = sqlx::query_scalar(
        "select coalesce(max(generation), 0) from executions where conversation_id=$1",
    )
    .bind(run.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let latest: Option<(Uuid, i32, Option<i64>, i64)> = sqlx::query_as(
        "select r.input_command_id, r.finish_count, i.input_seq, e.generation
           from runs r
           join executions e on e.id = r.execution_id
           left join inputs i on i.command_id = r.input_command_id
          where r.conversation_id=$1
          order by i.input_seq desc nulls last, r.started_at desc, r.input_command_id desc
          limit 1",
    )
    .bind(run.conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((latest_command, finish_count, _, generation)) = latest else {
        return Ok(());
    };
    // Конец прошлого поколения не сеет серию нового: запуск мог пройти без первого
    // ввода, и поздний факт старого журнала пережил бы сброс серии.
    if generation < current_generation {
        return Ok(());
    }
    if latest_command != input_command_id {
        return Ok(());
    }
    // Тот же конец хода, пришедший повторно. Ход различает номер конца, а не часы
    // машины: приписанный удачный ход может прийти с тем же временем.
    if queue.failure_run_command == Some(input_command_id)
        && finish_count <= queue.failure_finish_count
    {
        return Ok(());
    }
    match RunEnd::try_from(end) {
        Ok(RunEnd::Completed) => {
            let paused = has_failure(&queue);
            if paused {
                queue
                    .pause_reasons
                    .0
                    .retain(|reason| *reason != PauseReason::RepeatedFailure);
            }
            reset_streak_in_tx(conn, &mut queue).await?;
            if paused {
                save(conn, &mut queue, Some(run.execution_id), correlation_id).await?;
            }
            Ok(())
        }
        Ok(RunEnd::Failed) if !crate::session_tools::continuations::is_retryable(&failure) => {
            let Some(signature) = failure.signature else {
                return store_streak_in_tx(
                    conn,
                    &mut queue,
                    None,
                    0,
                    input_command_id,
                    finish_count,
                    machine_time_ms,
                )
                .await;
            };
            let count = if queue.failure_signature.as_deref() == Some(signature.as_str())
                && queue.failure_count > 0
            {
                queue.failure_count + 1
            } else {
                1
            };
            store_streak_in_tx(
                conn,
                &mut queue,
                Some(signature),
                count,
                input_command_id,
                finish_count,
                machine_time_ms,
            )
            .await?;
            if count >= LIMIT as i32 && !has_failure(&queue) {
                queue.pause_reasons.0.push(PauseReason::RepeatedFailure);
                save(conn, &mut queue, Some(run.execution_id), correlation_id).await?;
            }
            Ok(())
        }
        // Прерванный ход и временный отказ серию заканчивают, но уже поставленную
        // паузу не снимают: это не доказательство, что причина ушла.
        _ => {
            store_streak_in_tx(
                conn,
                &mut queue,
                None,
                0,
                input_command_id,
                finish_count,
                machine_time_ms,
            )
            .await
        }
    }
}

/// Владелец продолжил работу: своей кнопкой «Продолжить» или сообщением. Агентский
/// ввод сюда не попадает.
pub async fn clear_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue = lock_queue(conn, conversation_id).await?;
    let paused = has_failure(&queue);
    if !paused {
        return Ok(());
    }
    queue
        .pause_reasons
        .0
        .retain(|reason| *reason != PauseReason::RepeatedFailure);
    reset_streak_in_tx(conn, &mut queue).await?;
    save(conn, &mut queue, None, correlation_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changing_reference_does_not_change_the_signature() {
        let first = signature(
            "authentication_failed",
            "organization disabled (Reference: TS-1001)",
        );
        let second = signature(
            "authentication_failed",
            "organization disabled (Reference: TS-2002)",
        );
        assert_eq!(first, second);
        assert_eq!(
            first,
            signature(
                "authentication_failed",
                "  Organization   disabled\n(Reference: TS-9999)"
            )
        );
    }

    #[test]
    fn a_different_error_or_category_changes_the_signature() {
        let disabled = signature("authentication_failed", "organization disabled");
        assert_ne!(
            disabled,
            signature("authentication_failed", "billing is suspended")
        );
        assert_ne!(
            disabled,
            signature("invalid_request", "organization disabled")
        );
    }

    #[test]
    fn a_meaningful_status_code_is_not_an_identifier() {
        assert_ne!(
            signature("authentication_failed", "401: denied"),
            signature("authentication_failed", "403: denied")
        );
    }

    #[test]
    fn a_letter_only_reference_is_the_same_error() {
        assert_eq!(
            signature(
                "authentication_failed",
                "organization disabled (Reference: ABC)"
            ),
            signature(
                "authentication_failed",
                "organization disabled (Reference: DEF)"
            )
        );
        assert_eq!(
            signature("invalid_request", "request id=req-one failed"),
            signature("invalid_request", "request id=req-two failed")
        );
        assert_eq!(
            signature("invalid_request", "Reference:ABC"),
            signature("invalid_request", "Reference:DEF")
        );
    }

    #[test]
    fn ordinary_sentences_keep_their_words() {
        assert_ne!(
            signature("invalid_request", "request failed"),
            signature("invalid_request", "request rejected")
        );
    }

    #[test]
    fn timestamps_and_ids_do_not_split_one_error() {
        let first = signature(
            "server_error",
            "failed at 2020-01-01T10:00:00.123Z (request 00000000-0000-4000-8000-000000000001)",
        );
        let second = signature(
            "server_error",
            "failed at 2020-02-02T11:22:33.000Z (request 00000000-0000-4000-8000-000000000002)",
        );
        assert_eq!(first, second);
    }
}
