//! Полная замена списка Codex. Потолки совпадают с гейтом Pi и журналом.

use crate::adapter::{TodoItem, TodoStatus};
use serde_json::{Value, json};

const MAX_ITEMS: usize = 256;
const MAX_TEXT: usize = 4096;
const MAX_BYTES: usize = 262_144;
// До подтверждения app-server держим не более 4 МиБ текста за исполнение.
const MAX_PENDING: usize = 16;
const RECEIPT_PREFIX: &str = "Checklist validated, pending Codex completion. Reference ";

pub(super) fn tool() -> Value {
    json!({
        "name": "todo_write",
        "description": "Show the owner progress on a multi-step task. Send the whole checklist when work starts and on actual changes, keeping completed entries. Use [] to clear. Keep technical coordination on plan_* separate. Up to 256 items, 4096 UTF-8 bytes per content, 256 KiB total. Main thread only.",
        "annotations": {"readOnlyHint": true},
        "inputSchema": {
            "type":"object", "additionalProperties":false, "required":["todos"],
            "properties":{"todos":{
                "type":"array", "maxItems":MAX_ITEMS,
                "items":{
                    "type":"object", "additionalProperties":false, "required":["content","status"],
                    "properties":{
                        "content":{"type":"string","minLength":1,"maxLength":MAX_TEXT},
                        "status":{"type":"string","enum":["pending","in_progress","completed","cancelled"]}
                    }
                }
            }}
        }
    })
}

pub(super) fn parse(arguments: &Value) -> Option<Vec<TodoItem>> {
    let raw = arguments.get("todos")?.as_array()?;
    if arguments.as_object()?.len() != 1 || raw.len() > MAX_ITEMS {
        return None;
    }
    let mut items = Vec::with_capacity(raw.len());
    let mut bytes = 0;
    for entry in raw {
        let text = entry.get("content")?.as_str()?;
        if entry.as_object()?.len() != 2
            || text.len() > MAX_TEXT
            || text.trim().is_empty()
            || text.contains('\0')
        {
            return None;
        }
        let status = match entry.get("status")?.as_str()? {
            "pending" => TodoStatus::Pending,
            "in_progress" => TodoStatus::InProgress,
            "completed" => TodoStatus::Completed,
            "cancelled" => TodoStatus::Cancelled,
            _ => return None,
        };
        // Запас на поля записи, как у Pi. Успешный список не должен усекаться в журнале.
        bytes += text.len() + 32;
        if bytes > MAX_BYTES {
            return None;
        }
        items.push(TodoItem {
            text: text.to_owned(),
            status,
        });
    }
    (serde_json::to_vec(arguments).ok()?.len() <= MAX_BYTES).then_some(items)
}

/// Соединение relay общее для нескольких вызовов. Только app-server подтверждает ход,
/// поэтому до его успешного завершения вызова список остаётся у брокера.
#[derive(Default)]
pub(super) struct Calls {
    active: Option<(String, String)>,
    retired: u64,
    pending: Vec<Pending>,
}

struct Pending {
    call: String,
    conn: u64,
    rpc_id: Value,
    receipt: String,
    items: Vec<TodoItem>,
}

impl Calls {
    pub fn begin(&mut self, thread: &str, turn: &str) {
        self.pending.clear();
        self.active = Some((thread.to_owned(), turn.to_owned()));
    }

    pub fn end(&mut self) {
        self.active = None;
        self.pending.clear();
    }

    pub fn retire(&mut self, last: u64) {
        self.end();
        self.retired = last;
    }

    pub fn stage(
        &mut self,
        conn: u64,
        rpc_id: &Value,
        meta: &Value,
        items: Vec<TodoItem>,
    ) -> Option<String> {
        let (active_thread, active_turn) = self.active.as_ref()?;
        let thread = meta.get("threadId")?.as_str()?;
        // Служебный заголовок хода необязателен. Если он задаёт ход,
        // противоречие отсекаем ещё до ответа relay.
        let turn = meta.pointer("/x-codex-turn-metadata/turn_id");
        let call = meta.get("callId")?.as_str()?;
        let valid_rpc = rpc_id.is_i64()
            || rpc_id.is_u64()
            || rpc_id
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= 1024);
        if !valid_rpc
            || conn <= self.retired
            || thread.is_empty()
            || thread != active_thread
            || turn.is_some_and(|id| id.as_str() != Some(active_turn.as_str()))
            || call.is_empty()
            || call.len() > 1024
            || self.pending.len() >= MAX_PENDING
            || self
                .pending
                .iter()
                .any(|p| p.call == call || (p.conn == conn && p.rpc_id == *rpc_id))
        {
            return None;
        }
        let receipt = format!("{RECEIPT_PREFIX}{}", uuid::Uuid::now_v7());
        self.pending.push(Pending {
            call: call.to_owned(),
            conn,
            rpc_id: rpc_id.clone(),
            receipt: receipt.clone(),
            items,
        });
        Some(receipt)
    }

    pub fn cancel(&mut self, conn: u64, rpc_id: Option<&Value>) {
        self.pending
            .retain(|p| p.conn != conn || rpc_id.is_some_and(|id| *id != p.rpc_id));
    }

    pub fn finish(&mut self, item: &Value) -> Option<Vec<TodoItem>> {
        let call = item.get("id")?.as_str()?;
        let index = self.pending.iter().position(|p| p.call == call)?;
        // После переподключения повтор старой квитанции с тем же callId
        // не должен погасить новый вызов.
        if let Some(text) = item
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            && text.starts_with(RECEIPT_PREFIX)
            && text != self.pending[index].receipt
        {
            return None;
        }
        let pending = self.pending.remove(index);
        let [part] = item.pointer("/result/content")?.as_array()?.as_slice() else {
            return None;
        };
        let valid = item["status"] == "completed"
            && item["error"].is_null()
            && matches!(
                item["result"].get("isError"),
                None | Some(Value::Bool(false))
            )
            && part["type"] == "text"
            && part["text"].as_str() == Some(pending.receipt.as_str())
            && parse(&item["arguments"])? == pending.items;
        if !valid {
            return None;
        }
        // Успех полной замены вытесняет все более ранние незавершённые
        // записи в порядке приёма брокером. Отказ вытеснять их не должен.
        self.pending.drain(..index);
        Some(pending.items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(calls: &mut Calls, conn: u64, call: &str) -> Option<Value> {
        let arguments = json!({"todos":[{"content":"step","status":"pending"}]});
        let receipt = calls.stage(
            conn,
            &json!(1),
            &json!({"threadId":"main","callId":call}),
            parse(&arguments)?,
        )?;
        Some(
            json!({"id": call, "status": "completed", "arguments":arguments,
            "result":{"content":[{"type":"text","text":receipt}]}}),
        )
    }

    #[test]
    fn only_a_matching_success_consumes_a_list_once() {
        let mut calls = Calls::default();
        assert!(stage(&mut calls, 1, "a").is_none());
        calls.begin("main", "turn");
        for meta in [
            json!({}),
            json!({"threadId":"child","callId":"a"}),
            json!({"threadId":"main","callId":null}),
            json!({"threadId":"main","callId":"a","x-codex-turn-metadata":{"turn_id":"old"}}),
        ] {
            assert!(calls.stage(1, &json!(1), &meta, vec![]).is_none());
        }
        for (path, value) in [
            ("/arguments/todos", json!([])),
            ("/status", json!("failed")),
            ("/result/content/0/text", json!("other")),
        ] {
            let item = stage(&mut calls, 1, "a").unwrap();
            let mut bad = item.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(calls.finish(&bad).is_none());
            assert!(calls.finish(&item).is_none());
        }
        let item = stage(&mut calls, 1, "a").unwrap();
        assert!(stage(&mut calls, 2, "a").is_none());
        assert_eq!(
            calls.finish(&item).unwrap(),
            parse(&item["arguments"]).unwrap()
        );
        assert!(calls.finish(&item).is_none());
    }

    #[test]
    fn later_success_supersedes_older_writes_but_failure_does_not() {
        let mut calls = Calls::default();
        calls.begin("main", "turn");
        let first = stage(&mut calls, 1, "a").unwrap();
        let second = stage(&mut calls, 2, "b").unwrap();
        let mut third = stage(&mut calls, 3, "c").unwrap();
        third["result"] = Value::Null;
        assert!(calls.finish(&third).is_none());
        assert!(calls.finish(&second).is_some());
        assert!(calls.finish(&first).is_none());
        assert!(calls.pending.is_empty());
    }

    #[test]
    fn retired_receipt_does_not_consume_a_reused_call_id() {
        let mut calls = Calls::default();
        calls.begin("main", "turn");
        let old = stage(&mut calls, 1, "a").unwrap();
        calls.retire(1);
        calls.begin("main", "turn");
        let current = stage(&mut calls, 2, "a").unwrap();
        assert!(calls.finish(&old).is_none());
        assert!(calls.finish(&current).is_some());
    }

    #[test]
    fn cancellation_and_restart_do_not_cross_connections_or_turns() {
        let mut calls = Calls::default();
        calls.begin("main", "turn");
        let first = stage(&mut calls, 1, "a").unwrap();
        let other = stage(&mut calls, 2, "b").unwrap();
        calls.cancel(1, Some(&json!(1)));
        assert!(calls.finish(&first).is_none());
        assert!(calls.finish(&other).is_some());
        let disconnected = stage(&mut calls, 2, "b").unwrap();
        calls.cancel(2, None);
        assert!(calls.finish(&disconnected).is_none());
        let late = stage(&mut calls, 1, "a").unwrap();
        calls.end();
        calls.begin("main", "turn");
        assert!(calls.finish(&late).is_none());
        calls.retire(2);
        calls.begin("main", "turn");
        assert!(stage(&mut calls, 1, "a").is_none());
        assert!(stage(&mut calls, 3, "a").is_some());
    }
}
