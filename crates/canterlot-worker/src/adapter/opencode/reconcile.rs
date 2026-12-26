//! Сверка по проекциям. Replay у сервера нет: `/api/event` не умеет `Last-Event-ID`, а `/log`
//! на CLI пуст, поэтому всё, что потеряно, читается из `.../message`, `.../inbox`,
//! `.../permission` и `.../form`. Один путь на разрыв потока и на запуск после падения.
//!
//! Порядок важен: подписка раньше чтения. Событие либо придёт живым, либо уже видно здесь.

pub mod capture;
pub mod full_history;
pub mod prefix;

use super::{
    PATCH_BATCH,
    events::{RunFailure, RunOutcome},
    http::{Http, HttpError},
};
use serde_json::Value;
use std::{collections::HashSet, ops::RangeInclusive, time::Duration};
use tokio::task::JoinSet;

const READ_WAIT: Duration = Duration::from_secs(10);
const PAGE_SIZE: usize = 100;
/// Сверх этого хвост длинной сессии не читается: потерян может быть только её конец.
const MAX_PAGES: usize = 20;
/// Картинки лежат в сообщениях прямо в base64, поэтому страницы считаются ещё и по байтам.
pub(super) const MAX_TAIL_BYTES: usize = 256 * 1024 * 1024;

/// Что известно о сессии после подписки.
pub struct Snapshot {
    pub running: bool,
    pub inbox: Vec<String>,
    pub children: Vec<String>,
    pub permissions: Vec<Value>,
    pub forms: Vec<Value>,
    /// Хвост истории, старое раньше.
    pub messages: Vec<Value>,
    /// Хвост оборван на сообщении, которое не прочитать; раньше него история неизвестна.
    pub truncated: bool,
}

impl Snapshot {
    /// Терминал без идентификатора команды доказывает только читаемая история:
    /// после ввода допустимы только явно влитые в его ход пользовательские сообщения.
    pub(super) fn input_terminal(
        &self,
        id: &str,
        steers: &HashSet<String>,
    ) -> Option<(RangeInclusive<usize>, RunOutcome)> {
        if self.running || self.truncated || self.inbox.iter().any(|entry| entry == id) {
            return None;
        }
        let start = self
            .messages
            .iter()
            .position(|message| kind(message) == "user" && id_of(message) == Some(id))?;
        let mut delivered_steers = HashSet::new();
        for (index, message) in self.messages.iter().enumerate().skip(start + 1) {
            match kind(message) {
                "user" => {
                    let steer = id_of(message)?;
                    if !steers.contains(steer)
                        || !delivered_steers.insert(steer)
                        || self.inbox.iter().any(|entry| entry == steer)
                    {
                        return None;
                    }
                }
                "idle" => {
                    let outcome = match message.get("outcome").and_then(Value::as_str)? {
                        "succeeded" => RunOutcome::Succeeded,
                        "failed" => {
                            RunOutcome::Failed(RunFailure::from_error(message.get("error")))
                        }
                        "interrupted" => RunOutcome::Interrupted,
                        _ => return None,
                    };
                    return Some((start..=index, outcome));
                }
                _ => {}
            }
        }
        None
    }
}

fn items(reply: &Value) -> Vec<Value> {
    reply
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn kind(item: &Value) -> &str {
    item.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn id_of(item: &Value) -> Option<&str> {
    item.get("id").and_then(Value::as_str)
}

// Последний период и тот, что перед ним. Потерять можно только конец работы, а `idle`
// отделяет периоды: второй с конца — граница, раньше него всё уже было прочитано живьём.
pub async fn tail_within(
    http: &Http,
    session: &str,
    budget: usize,
) -> Result<(Vec<Value>, bool), HttpError> {
    let mut messages = Vec::new();
    let mut truncated = false;
    let mut idle = 0;
    let mut spent = 0;
    let mut size = PAGE_SIZE;
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    while pages < MAX_PAGES {
        let query = match &cursor {
            Some(cursor) => format!("limit={size}&cursor={cursor}"),
            None => format!("limit={size}&order=desc"),
        };
        let path = format!("/api/session/{session}/message?{query}");
        let (reply, bytes) = match http.get_measured(&path, READ_WAIT).await {
            // Вложения и картинки лежат в сообщениях прямо в base64.
            Err(HttpError::TooLarge | HttpError::Decode) if size > 1 => {
                size = (size / 4).max(1);
                continue;
            }
            // Курсор приходит только в ответе, поэтому мимо этого сообщения не пройти. Сессия
            // важнее: хвост короче, но без него ход не запустить и сообщение не уйдёт из него.
            Err(HttpError::TooLarge | HttpError::Decode) => {
                truncated = true;
                break;
            }
            other => other?,
        };
        pages += 1;
        spent += bytes;
        let page = items(&reply);
        let last_page = page.len() < size;
        size = (size * 4).min(PAGE_SIZE);
        for item in page {
            if kind(&item) == "idle" {
                idle += 1;
                if idle == 2 {
                    messages.reverse();
                    return Ok((messages, false));
                }
            }
            messages.push(item);
        }
        cursor = reply
            .pointer("/cursor/next")
            .and_then(Value::as_str)
            .filter(|_| !last_page)
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
        if spent >= budget {
            truncated = true;
            break;
        }
    }
    messages.reverse();
    Ok((messages, truncated))
}

fn missing_is_empty(reply: Result<Value, HttpError>) -> Result<Value, HttpError> {
    match reply {
        Err(HttpError::Status { status: 404, .. }) => Ok(Value::Null),
        other => other,
    }
}

/// Запросы и формы владельцев: у сессии с сотнями потомков последовательные чтения
/// не укладываются в срок старта, поэтому владельцы читаются пачками. Порядок
/// владельцев сохраняется: сначала своя сессия, дальше как в списке.
async fn projections_of(
    http: &Http,
    owners: &[String],
) -> Result<(Vec<Value>, Vec<Value>), HttpError> {
    let mut permissions = Vec::new();
    let mut forms = Vec::new();
    for chunk in owners.chunks(PATCH_BATCH) {
        let mut reads = JoinSet::new();
        for (index, owner) in chunk.iter().enumerate() {
            let (http, path) = (http.clone(), format!("/api/session/{owner}"));
            reads.spawn(async move {
                let permissions = items(&missing_is_empty(
                    http.get(&format!("{path}/permission"), READ_WAIT).await,
                )?);
                let forms = items(&missing_is_empty(
                    http.get(&format!("{path}/form"), READ_WAIT).await,
                )?);
                Ok::<_, HttpError>((index, permissions, forms))
            });
        }
        let mut batch = Vec::with_capacity(chunk.len());
        while let Some(done) = reads.join_next().await {
            match done.map_err(|_| HttpError::Lost)? {
                Ok(found) => batch.push(found),
                Err(error) => return Err(error),
            }
        }
        batch.sort_by_key(|(index, _, _)| *index);
        for (_, owner_permissions, owner_forms) in batch {
            permissions.extend(owner_permissions);
            forms.extend(owner_forms);
        }
    }
    Ok((permissions, forms))
}

/// Потомок мог родиться в разрыве: о нём знает только список сессий.
async fn children_of(
    http: &Http,
    session: &str,
    known: Vec<String>,
) -> Result<Vec<String>, HttpError> {
    let mut children: HashSet<String> = known.into_iter().collect();
    let mut query = format!("parentID={session}&limit={PAGE_SIZE}");
    for _ in 0..MAX_PAGES {
        let reply = http.get(&format!("/api/session?{query}"), READ_WAIT).await;
        let reply = missing_is_empty(reply)?;
        let page = items(&reply);
        children.extend(page.iter().filter_map(id_of).map(str::to_owned));
        let next = reply.pointer("/cursor/next").and_then(Value::as_str);
        let (true, Some(cursor)) = (page.len() == PAGE_SIZE, next) else {
            break;
        };
        query = format!("limit={PAGE_SIZE}&cursor={cursor}");
    }
    Ok(children.into_iter().collect())
}

async fn is_running(http: &Http, session: &str) -> Result<bool, HttpError> {
    let active = http.get("/api/session/active", READ_WAIT).await?;
    Ok(active
        .get("data")
        .is_some_and(|data| data.get(session).is_some()))
}

pub async fn read(http: &Http, session: &str, known: Vec<String>) -> Result<Snapshot, HttpError> {
    let running = is_running(http, session).await?;
    let inbox = http
        .get(&format!("/api/session/{session}/inbox"), READ_WAIT)
        .await?;
    let children = children_of(http, session, known).await?;
    let owners: Vec<String> = std::iter::once(session.to_owned())
        .chain(children.iter().cloned())
        .collect();
    let (permissions, forms) = projections_of(http, &owners).await?;
    let (messages, truncated) = tail_within(http, session, MAX_TAIL_BYTES).await?;
    // Ввод мог лечь уже после первого чтения: история его покажет, а тот ответ ещё нет.
    let running = running || is_running(http, session).await?;
    Ok(Snapshot {
        running,
        inbox: items(&inbox)
            .iter()
            .filter_map(id_of)
            .map(str::to_owned)
            .collect(),
        children,
        permissions,
        forms,
        messages,
        truncated,
    })
}

/// Итог последнего периода, если он закончился после ввода `after`.
pub fn last_outcome<'a>(messages: &'a [Value], after: Option<&str>) -> Option<&'a Value> {
    let from = after
        .and_then(|id| messages.iter().position(|item| id_of(item) == Some(id)))
        .unwrap_or(0);
    messages[from..]
        .iter()
        .rev()
        .find(|item| kind(item) == "idle")
}

pub fn delivered(messages: &[Value], id: &str) -> bool {
    messages.iter().any(|item| id_of(item) == Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_terminal_history_requires_the_exact_finished_input() {
        let input = json!({"id": "msg_fixture", "type": "user"});
        let idle = json!({"id": "idle_fixture", "type": "idle", "outcome": "succeeded"});
        let later = json!({"id": "msg_later", "type": "user"});
        let mut snapshot = Snapshot {
            running: false,
            inbox: Vec::new(),
            children: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            messages: vec![idle.clone(), input.clone()],
            truncated: false,
        };
        let id = "msg_fixture";
        let none = HashSet::new();
        assert!(snapshot.input_terminal(id, &none).is_none());
        snapshot.messages = vec![input.clone(), later, idle.clone()];
        assert!(snapshot.input_terminal(id, &none).is_none());
        snapshot.messages = vec![input, idle];
        assert!(snapshot.input_terminal("msg_unknown", &none).is_none());
        snapshot.running = true;
        assert!(snapshot.input_terminal(id, &none).is_none());
        snapshot.running = false;
        snapshot.truncated = true;
        assert!(snapshot.input_terminal(id, &none).is_none());
        snapshot.truncated = false;
        snapshot.inbox.push(id.into());
        assert!(snapshot.input_terminal(id, &none).is_none());
        snapshot.inbox.clear();
        let (period, outcome) = snapshot.input_terminal(id, &none).unwrap();
        assert_eq!(period, 0..=1);
        assert!(matches!(outcome, RunOutcome::Succeeded));
    }
    #[test]
    fn native_terminal_history_only_accepts_delivered_distinct_steers_for_the_current_input() {
        let user = |id| json!({"id": id, "type": "user"});
        let idle = json!({"id": "idle_fixture", "type": "idle", "outcome": "succeeded"});
        let snapshot = Snapshot {
            running: false,
            inbox: Vec::new(),
            children: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
            messages: vec![
                user("older_steer"),
                user("msg_fixture"),
                user("steer_one"),
                user("steer_two"),
                idle.clone(),
            ],
            truncated: false,
        };
        let steers = ["steer_one".into(), "steer_two".into()]
            .into_iter()
            .collect();
        let id = "msg_fixture";
        let (period, _) = snapshot.input_terminal(id, &steers).unwrap();
        assert_eq!(period, 1..=4);

        let mut snapshot = snapshot;
        snapshot.inbox.push("steer_two".into());
        assert!(snapshot.input_terminal(id, &steers).is_none());
        snapshot.inbox.clear();
        snapshot.messages.insert(3, user("steer_one"));
        assert!(snapshot.input_terminal(id, &steers).is_none());
        snapshot.messages[3] = user("older_steer");
        assert!(snapshot.input_terminal(id, &steers).is_none());
        snapshot.messages[3] = user("unrelated");
        assert!(snapshot.input_terminal(id, &steers).is_none());
    }
}
