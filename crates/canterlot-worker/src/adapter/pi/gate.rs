//! Протокол гейта Pi: разбор уведомлений и подтверждений, ожидающие решения
//! карточки и порядок отказа при сужении режима или прерывании.
//!
//! Уведомление гейта — единственный источник правды о вызове: оно приходит и
//! для вложенных вызовов codemode, у которых нет `toolcall_end` в ленте. Всё,
//! что не совпало по nonce, — чужой диалог расширения владельца.

use super::events::RunMode;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub const GATE_MARKER: &str = "canterlot.gate";
pub const DECISION_MARKER: &str = "canterlot.decision";
pub const PERMISSION_TITLE_PREFIX: &str = "canterlot.permission:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateDecision {
    Free,
    Ask,
    Deny,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GateNotice {
    pub tool_call_id: String,
    pub parent_tool_call_id: Option<String>,
    pub tool_name: String,
    pub input: Value,
    pub decision: GateDecision,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionAck {
    pub tool_call_id: String,
    pub allowed: bool,
}

/// Классификация кадра `extension_ui_request`.
#[derive(Clone, Debug, PartialEq)]
pub enum UiFrame {
    Notice(GateNotice),
    Decision(DecisionAck),
    Confirm {
        ui_id: String,
        notice: GateNotice,
    },
    /// Диалог чужого расширения: его надо погасить отменой.
    ForeignDialog {
        ui_id: String,
        method: String,
    },
    /// Служебный кадр или чужое уведомление без диалога.
    Other,
}

fn as_nonempty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn parse_notice(message: &str, nonce: &str) -> Option<GateNotice> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(GATE_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    let decision = match value.get("decision").and_then(Value::as_str)? {
        "free" => GateDecision::Free,
        "ask" => GateDecision::Ask,
        "deny" => GateDecision::Deny,
        _ => return None,
    };
    Some(GateNotice {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        parent_tool_call_id: as_nonempty_str(value.get("parentToolCallId")),
        tool_name: as_nonempty_str(value.get("toolName"))?,
        input: value.get("input").cloned().unwrap_or(Value::Null),
        decision,
    })
}

fn parse_decision(message: &str, nonce: &str) -> Option<DecisionAck> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("marker").and_then(Value::as_str) != Some(DECISION_MARKER) {
        return None;
    }
    if value.get("nonce").and_then(Value::as_str) != Some(nonce) {
        return None;
    }
    Some(DecisionAck {
        tool_call_id: as_nonempty_str(value.get("toolCallId"))?,
        allowed: value.get("allowed").and_then(Value::as_bool)?,
    })
}

/// Разбирает кадр только со своим nonce. Остальные диалоги — чужие.
pub fn classify(frame: &Value, nonce: &str) -> UiFrame {
    if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request") {
        return UiFrame::Other;
    }
    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let message = frame.get("message").and_then(Value::as_str);
    if method == "notify" {
        if let Some(message) = message {
            if let Some(notice) = parse_notice(message, nonce) {
                return UiFrame::Notice(notice);
            }
            if let Some(ack) = parse_decision(message, nonce) {
                return UiFrame::Decision(ack);
            }
        }
        return UiFrame::Other;
    }
    if !matches!(method, "confirm" | "select" | "input" | "editor") {
        return UiFrame::Other;
    }
    let Some(ui_id) = as_nonempty_str(frame.get("id")) else {
        return UiFrame::Other;
    };
    if method == "confirm" {
        let title = frame.get("title").and_then(Value::as_str).unwrap_or("");
        let wanted = format!("{PERMISSION_TITLE_PREFIX}{nonce}");
        if title == wanted
            && let Some(notice) = message.and_then(|message| parse_notice(message, nonce))
        {
            return UiFrame::Confirm { ui_id, notice };
        }
    }
    UiFrame::ForeignDialog {
        ui_id,
        method: method.to_owned(),
    }
}

/// Карточка разрешения в форме OpenCode: `bash` показывает команду, правка —
/// файл, остальные — весь вход. Полный вход остаётся в уведомлении гейта.
pub fn permission_payload(notice: &GateNotice) -> Value {
    let mut payload = json!({
        "tool_name": notice.tool_name,
        "tool_use_id": notice.tool_call_id,
        "agent": "orchestrator",
        "deny_also_interrupts": false,
    });
    match notice.tool_name.as_str() {
        "bash" => {
            payload["command"] = match notice.input.get("command") {
                Some(Value::String(command)) => Value::String(command.clone()),
                Some(other) => other.clone(),
                None => notice.input.clone(),
            };
        }
        "edit" | "write" => {
            let path = notice.input.get("path").cloned().unwrap_or(Value::Null);
            payload["input"] = json!({"file_path": path});
        }
        _ => payload["input"] = notice.input.clone(),
    }
    payload
}

/// Итог отказа от ожидающих подтверждений: кадры для Pi и запросы к закрытию.
#[derive(Debug, Default, PartialEq)]
pub struct Invalidate {
    pub frames: Vec<Value>,
    pub closed: Vec<String>,
}

impl Invalidate {
    fn push(&mut self, request_id: &str, ui_id: Option<&str>, cancelled: bool) {
        self.closed.push(request_id.to_owned());
        if let Some(ui_id) = ui_id {
            self.frames.push(if cancelled {
                json!({"type": "extension_ui_response", "id": ui_id, "cancelled": true})
            } else {
                json!({"type": "extension_ui_response", "id": ui_id, "confirmed": false})
            });
        }
    }
}

/// Что делать с уведомлением гейта.
#[derive(Debug, PartialEq, Eq)]
pub enum NoticeAction {
    /// Свободный вызов: карточка разрешена политикой режима.
    ReleaseFree,
    /// Отказ гейта: карточка остаётся без разрешения, текст отказа придёт результатом.
    ReleaseDenied,
    /// Вопрос владельцу: открыть запрос с этим id.
    Open(String),
    /// Прерывание или неизвестный режим: ничего не открываем.
    Ignore,
}

/// Итог подтверждения.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    Attach(String),
    /// Подтверждение пришло во время прерывания: ответить отменой.
    RefuseCancelled,
    /// Нет открытого запроса: ответить `confirmed:false`, чтобы Pi не ждал.
    Unmatched,
}

struct PendingAsk {
    tool_call_id: String,
    ui_id: Option<String>,
    answered: bool,
}

pub struct Gate {
    nonce: String,
    mode: RunMode,
    pending: BTreeMap<String, PendingAsk>,
    calls: HashMap<String, String>,
    acks: HashMap<String, bool>,
    aborting: bool,
    counter: u64,
}

impl Gate {
    pub fn new(nonce: impl Into<String>, mode: RunMode) -> Self {
        Self {
            nonce: nonce.into(),
            mode,
            pending: BTreeMap::new(),
            calls: HashMap::new(),
            acks: HashMap::new(),
            aborting: false,
            counter: 0,
        }
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn set_nonce(&mut self, nonce: impl Into<String>) {
        self.nonce = nonce.into();
    }

    pub fn set_mode(&mut self, mode: RunMode) {
        self.mode = mode;
    }

    pub fn mode(&self) -> RunMode {
        self.mode
    }

    pub fn aborting(&self) -> bool {
        self.aborting
    }

    pub fn on_notice(&mut self, notice: &GateNotice) -> NoticeAction {
        match notice.decision {
            GateDecision::Free => NoticeAction::ReleaseFree,
            GateDecision::Deny => NoticeAction::ReleaseDenied,
            GateDecision::Ask if !self.aborting => {
                self.counter += 1;
                let request_id = format!("pi_permission_{}", self.counter);
                self.pending.insert(
                    request_id.clone(),
                    PendingAsk {
                        tool_call_id: notice.tool_call_id.clone(),
                        ui_id: None,
                        answered: false,
                    },
                );
                self.calls
                    .insert(notice.tool_call_id.clone(), request_id.clone());
                NoticeAction::Open(request_id)
            }
            GateDecision::Ask => NoticeAction::Ignore,
        }
    }

    pub fn on_confirm(&mut self, tool_call_id: &str, ui_id: &str) -> ConfirmAction {
        if self.aborting {
            return ConfirmAction::RefuseCancelled;
        }
        let Some(request_id) = self.calls.get(tool_call_id).cloned() else {
            return ConfirmAction::Unmatched;
        };
        let Some(pending) = self.pending.get_mut(&request_id) else {
            return ConfirmAction::Unmatched;
        };
        if pending.answered || pending.ui_id.is_some() {
            return ConfirmAction::Unmatched;
        }
        pending.ui_id = Some(ui_id.to_owned());
        ConfirmAction::Attach(request_id)
    }

    pub fn on_decision(&mut self, ack: DecisionAck) {
        self.acks.insert(ack.tool_call_id, ack.allowed);
    }

    /// Забирает подтверждение владельца по вызову: оно могло прийти раньше нас.
    pub fn take_ack(&mut self, tool_call_id: &str) -> Option<bool> {
        self.acks.remove(tool_call_id)
    }

    /// Цель ответа: id вызова и, если подтверждение уже пришло, id диалога Pi.
    pub fn target(&self, request_id: &str) -> Result<(String, Option<String>), &'static str> {
        let pending = self
            .pending
            .get(request_id)
            .filter(|pending| !pending.answered)
            .ok_or("request_not_pending")?;
        Ok((pending.tool_call_id.clone(), pending.ui_id.clone()))
    }

    pub fn ui_of(&self, request_id: &str) -> Option<String> {
        self.pending
            .get(request_id)
            .and_then(|pending| pending.ui_id.clone())
    }

    pub fn mark_answered(&mut self, request_id: &str) {
        if let Some(pending) = self.pending.get_mut(request_id) {
            pending.answered = true;
        }
    }

    /// Прерывание: погасить все открытые подтверждения отменой.
    pub fn begin_abort(&mut self) -> Invalidate {
        self.aborting = true;
        let mut out = Invalidate::default();
        for (request_id, pending) in &self.pending {
            out.push(request_id, pending.ui_id.as_deref(), true);
        }
        self.forget_pending();
        out
    }

    pub fn end_abort(&mut self) {
        self.aborting = false;
    }

    /// Сужение режима: отказать открытым подтверждениям до записи нового режима.
    /// Режим меняет [`Gate::commit_mode`], уже после отправки кадров.
    pub fn tighten(&mut self) -> Invalidate {
        let mut out = Invalidate::default();
        for (request_id, pending) in &self.pending {
            out.push(request_id, pending.ui_id.as_deref(), false);
        }
        self.forget_pending();
        out
    }

    pub fn commit_mode(&mut self, mode: RunMode) {
        self.mode = mode;
    }

    fn forget_pending(&mut self) {
        self.pending.clear();
        self.calls.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn notify(value: Value) -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "n1",
            "method": "notify",
            "notifyType": "info",
            "message": value.to_string(),
        })
    }

    fn notice_value(tool_call_id: &str, nonce: &str, decision: &str) -> Value {
        json!({
            "marker": GATE_MARKER,
            "nonce": nonce,
            "toolCallId": tool_call_id,
            "parentToolCallId": null,
            "toolName": "bash",
            "input": {"command": "printf hi"},
            "decision": decision,
        })
    }

    fn confirm(tool_call_id: &str, nonce: &str) -> Value {
        json!({
            "type": "extension_ui_request",
            "id": "ui-1",
            "method": "confirm",
            "title": format!("{PERMISSION_TITLE_PREFIX}{nonce}"),
            "message": notice_value(tool_call_id, nonce, "ask").to_string(),
        })
    }

    fn ask_notice(tool_call_id: &str) -> GateNotice {
        GateNotice {
            tool_call_id: tool_call_id.into(),
            parent_tool_call_id: None,
            tool_name: "bash".into(),
            input: json!({"command": "printf hi"}),
            decision: GateDecision::Ask,
        }
    }

    #[test]
    fn notice_with_another_nonce_is_foreign() {
        let frame = notify(notice_value("call_1", "another", "ask"));
        assert_eq!(classify(&frame, NONCE), UiFrame::Other);

        let frame = confirm("call_1", "another");
        assert!(matches!(
            classify(&frame, NONCE),
            UiFrame::ForeignDialog { method, .. } if method == "confirm"
        ));
    }

    #[test]
    fn own_notice_and_confirm_are_recognised() {
        let frame = notify(notice_value("call_1", NONCE, "ask"));
        match classify(&frame, NONCE) {
            UiFrame::Notice(notice) => assert_eq!(notice.tool_call_id, "call_1"),
            other => panic!("{other:?}"),
        }
        match classify(&confirm("call_1", NONCE), NONCE) {
            UiFrame::Confirm { ui_id, notice } => {
                assert_eq!(ui_id, "ui-1");
                assert_eq!(notice.decision, GateDecision::Ask);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decision_ack_matches_by_tool_call_id() {
        let frame = notify(json!({
            "marker": DECISION_MARKER,
            "nonce": NONCE,
            "toolCallId": "call_1",
            "allowed": true,
        }));
        let UiFrame::Decision(ack) = classify(&frame, NONCE) else {
            panic!("expected decision");
        };
        let mut gate = Gate::new(NONCE, RunMode::Ask);
        gate.on_decision(ack);
        assert_eq!(gate.take_ack("call_1"), Some(true));
        assert_eq!(gate.take_ack("call_1"), None);
    }

    #[test]
    fn payload_shape_follows_the_tool() {
        let mut notice = ask_notice("call_1");
        let payload = permission_payload(&notice);
        assert_eq!(payload["tool_name"], "bash");
        assert_eq!(payload["tool_use_id"], "call_1");
        assert_eq!(payload["command"], "printf hi");
        assert_eq!(payload["deny_also_interrupts"], false);

        notice.tool_name = "write".into();
        notice.input = json!({"path": "/srv/file.txt", "content": "x"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");
        assert!(payload.get("command").is_none());

        notice.tool_name = "edit".into();
        notice.input = json!({"path": "/srv/file.txt", "edits": []});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");

        notice.tool_name = "read".into();
        notice.input = json!({"path": "/srv/file.txt"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["path"], "/srv/file.txt");
        assert!(payload.get("command").is_none());
    }

    #[test]
    fn tightening_denies_before_the_mode_changes() {
        let mut gate = Gate::new(NONCE, RunMode::Ask);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        assert_eq!(
            gate.on_confirm("call_1", "ui-1"),
            ConfirmAction::Attach(request_id.clone())
        );

        let out = gate.tighten();
        assert_eq!(out.closed, vec![request_id.clone()]);
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0]["confirmed"], false);
        // До commit_mode гейт ещё в старом режиме: запись файла идёт после кадров.
        assert_eq!(gate.mode(), RunMode::Ask);
        gate.commit_mode(RunMode::ReadOnly);
        assert_eq!(gate.mode(), RunMode::ReadOnly);
        assert!(gate.target(&request_id).is_err());
    }

    #[test]
    fn aborting_refuses_late_confirms_and_opens_nothing() {
        let mut gate = Gate::new(NONCE, RunMode::Ask);
        let _ = gate.begin_abort();
        assert_eq!(
            gate.on_confirm("call_1", "ui-1"),
            ConfirmAction::RefuseCancelled
        );
        assert_eq!(gate.on_notice(&ask_notice("call_2")), NoticeAction::Ignore);
        gate.end_abort();
        assert_eq!(gate.on_confirm("call_2", "ui-2"), ConfirmAction::Unmatched);
    }

    #[test]
    fn confirm_before_the_request_is_answered_with_false() {
        let mut gate = Gate::new(NONCE, RunMode::Ask);
        assert_eq!(gate.on_confirm("call_1", "ui-1"), ConfirmAction::Unmatched);
    }
}
