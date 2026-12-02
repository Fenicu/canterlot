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
    pub generation: u64,
    pub mode: RunMode,
    pub dialog_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionAck {
    pub tool_call_id: String,
    pub allowed: bool,
    pub generation: u64,
    pub dialog_id: String,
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
        generation: value.get("generation").and_then(Value::as_u64)?,
        mode: RunMode::parse(value.get("mode").and_then(Value::as_str)?)?,
        dialog_id: as_nonempty_str(value.get("dialogId")),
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
        generation: value.get("generation").and_then(Value::as_u64)?,
        dialog_id: as_nonempty_str(value.get("dialogId"))?,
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
    // Полный вход остаётся в карточке: две записи одного файла с разным
    // содержимым иначе выглядели бы одинаково. `command` и `file_path` —
    // сводка, которую PWA читает первой.
    let mut payload = json!({
        "tool_name": notice.tool_name,
        "tool_use_id": notice.tool_call_id,
        "agent": "orchestrator",
        "deny_also_interrupts": false,
        // `input` ниже — полный вход инструмента, а не повтор сводки. PWA
        // показывает его остальные поля; у Codex флага нет.
        "input_full": true,
        "input": notice.input.clone(),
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
            payload["input"]["file_path"] = path;
        }
        _ => {}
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
    /// Повторное уведомление по уже открытому вызову: вторую карточку не открываем.
    Duplicate,
    /// Прерывание или неизвестный режим: ничего не открываем.
    Ignore,
}

/// Итог подтверждения.
#[derive(Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    Attach(String),
    /// Подтверждение пришло во время прерывания: ответить отменой.
    RefuseCancelled,
    /// Политика ужесточилась после уведомления: ответить `confirmed:false`.
    RefuseStale,
    /// Нет открытого запроса: ответить `confirmed:false`, чтобы Pi не ждал.
    Unmatched,
}

/// Итог подтверждения гейта.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckOutcome {
    /// Нет ожидающего ответа: не кэшируем.
    Ignored,
    Matched,
    Mismatch,
}

struct PendingAsk {
    tool_call_id: String,
    ui_id: Option<String>,
    dialog_id: Option<String>,
    answered: bool,
    expected_allowed: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredAck {
    generation: u64,
    dialog_id: String,
    allowed: bool,
}

pub struct Gate {
    nonce: String,
    mode: RunMode,
    generation: u64,
    pending: BTreeMap<String, PendingAsk>,
    calls: HashMap<String, String>,
    acks: HashMap<String, StoredAck>,
    mismatches: HashMap<String, String>,
    aborting: bool,
    counter: u64,
}

/// Строгость режима: чем меньше, тем уже.
fn rank(mode: RunMode) -> u8 {
    match mode {
        RunMode::ReadOnly => 0,
        RunMode::Ask => 1,
        RunMode::Owner | RunMode::Bypass => 2,
    }
}

fn stricter(current: RunMode, previous: RunMode) -> bool {
    rank(current) < rank(previous)
}

impl Gate {
    pub fn new(nonce: impl Into<String>, mode: RunMode, generation: u64) -> Self {
        Self {
            nonce: nonce.into(),
            mode,
            generation,
            pending: BTreeMap::new(),
            calls: HashMap::new(),
            acks: HashMap::new(),
            mismatches: HashMap::new(),
            aborting: false,
            counter: 0,
        }
    }

    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    pub fn mode(&self) -> RunMode {
        self.mode
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn aborting(&self) -> bool {
        self.aborting
    }

    /// Есть открытое подтверждение: вливать в ход сейчас нельзя.
    pub fn has_open(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn set_policy(&mut self, mode: RunMode, generation: u64) {
        self.mode = mode;
        self.generation = generation;
    }

    pub fn on_notice(&mut self, notice: &GateNotice) -> NoticeAction {
        match notice.decision {
            GateDecision::Free => NoticeAction::ReleaseFree,
            GateDecision::Deny => NoticeAction::ReleaseDenied,
            GateDecision::Ask if !self.aborting => {
                // Повторное уведомление по уже открытому вызову не должно
                // порождать вторую карточку.
                if self
                    .calls
                    .get(&notice.tool_call_id)
                    .is_some_and(|request_id| self.pending.contains_key(request_id))
                {
                    return NoticeAction::Duplicate;
                }
                self.counter += 1;
                let request_id = format!("pi_permission_{}", self.counter);
                self.pending.insert(
                    request_id.clone(),
                    PendingAsk {
                        tool_call_id: notice.tool_call_id.clone(),
                        ui_id: None,
                        dialog_id: None,
                        answered: false,
                        expected_allowed: None,
                    },
                );
                self.calls
                    .insert(notice.tool_call_id.clone(), request_id.clone());
                NoticeAction::Open(request_id)
            }
            GateDecision::Ask => NoticeAction::Ignore,
        }
    }

    pub fn on_confirm(
        &mut self,
        tool_call_id: &str,
        ui_id: &str,
        notice: &GateNotice,
    ) -> ConfirmAction {
        if self.aborting {
            return ConfirmAction::RefuseCancelled;
        }
        let Some(request_id) = self.calls.get(tool_call_id).cloned() else {
            return ConfirmAction::Unmatched;
        };
        let Some(pending) = self.pending.get_mut(&request_id) else {
            return ConfirmAction::Unmatched;
        };
        // Подтверждение из старого поколения при ужесточившейся политике
        // исполнять нельзя: владелец видел другие правила.
        if notice.generation < self.generation && stricter(self.mode, notice.mode) {
            return ConfirmAction::RefuseStale;
        }
        if pending.answered || pending.ui_id.is_some() {
            return ConfirmAction::Unmatched;
        }
        let Some(dialog_id) = notice.dialog_id.clone() else {
            return ConfirmAction::Unmatched;
        };
        pending.ui_id = Some(ui_id.to_owned());
        pending.dialog_id = Some(dialog_id);
        ConfirmAction::Attach(request_id)
    }

    /// Подтверждение принимается только для ожидающего ответа и только с тем же
    /// диалогом и решением. Всё прочее — не наше доказательство.
    pub fn on_decision(&mut self, ack: DecisionAck) -> AckOutcome {
        let Some(request_id) = self.calls.get(&ack.tool_call_id) else {
            return AckOutcome::Ignored;
        };
        let Some(pending) = self.pending.get(request_id) else {
            return AckOutcome::Ignored;
        };
        let (Some(expected), Some(dialog_id)) =
            (pending.expected_allowed, pending.dialog_id.as_deref())
        else {
            return AckOutcome::Ignored;
        };
        if !pending.answered {
            return AckOutcome::Ignored;
        }
        if ack.dialog_id != dialog_id || ack.allowed != expected {
            self.mismatches.insert(
                ack.tool_call_id,
                "decision acknowledgement does not match the response".into(),
            );
            return AckOutcome::Mismatch;
        }
        self.acks.insert(
            ack.tool_call_id,
            StoredAck {
                generation: ack.generation,
                dialog_id: ack.dialog_id,
                allowed: ack.allowed,
            },
        );
        AckOutcome::Matched
    }

    /// Забирает подтверждение только при совпадении диалога и решения.
    pub fn take_ack(&mut self, tool_call_id: &str, dialog_id: &str, allowed: bool) -> bool {
        self.acks
            .remove(tool_call_id)
            .is_some_and(|ack| ack.dialog_id == dialog_id && ack.allowed == allowed)
    }

    pub fn take_mismatch(&mut self, tool_call_id: &str) -> Option<String> {
        self.mismatches.remove(tool_call_id)
    }

    /// Цель ответа: id вызова, id диалога Pi и ожидаемый ответ.
    pub fn target(
        &self,
        request_id: &str,
    ) -> Result<(String, Option<String>, Option<String>), &'static str> {
        let pending = self
            .pending
            .get(request_id)
            .filter(|pending| !pending.answered)
            .ok_or("request_not_pending")?;
        Ok((
            pending.tool_call_id.clone(),
            pending.ui_id.clone(),
            pending.dialog_id.clone(),
        ))
    }

    pub fn request_for_call(&self, tool_call_id: &str) -> Option<String> {
        self.calls.get(tool_call_id).cloned()
    }

    pub fn ui_of(&self, request_id: &str) -> Option<String> {
        self.pending
            .get(request_id)
            .and_then(|pending| pending.ui_id.clone())
    }

    pub fn dialog_of(&self, request_id: &str) -> Option<String> {
        self.pending
            .get(request_id)
            .and_then(|pending| pending.dialog_id.clone())
    }

    pub fn mark_answered(&mut self, request_id: &str, allowed: bool) {
        if let Some(pending) = self.pending.get_mut(request_id) {
            pending.answered = true;
            pending.expected_allowed = Some(allowed);
        }
    }

    /// Терминальный запрос больше не участвует в инвалидации и не ждёт ответа.
    pub fn remove(&mut self, request_id: &str) {
        if let Some(pending) = self.pending.remove(request_id) {
            if self.calls.get(&pending.tool_call_id).map(String::as_str) == Some(request_id) {
                self.calls.remove(&pending.tool_call_id);
            }
            self.acks.remove(&pending.tool_call_id);
            self.mismatches.remove(&pending.tool_call_id);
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
    /// Новую политику ставит [`Gate::set_policy`], уже после отправки кадров.
    pub fn tighten(&mut self) -> Invalidate {
        let mut out = Invalidate::default();
        for (request_id, pending) in &self.pending {
            out.push(request_id, pending.ui_id.as_deref(), false);
        }
        self.forget_pending();
        out
    }

    fn forget_pending(&mut self) {
        self.pending.clear();
        self.calls.clear();
        self.acks.clear();
        self.mismatches.clear();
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
            "generation": 3,
            "mode": "ask",
            "dialogId": "dialog-1",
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
            generation: 3,
            mode: RunMode::Ask,
            dialog_id: Some("dialog-1".into()),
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
            "generation": 3,
            "dialogId": "dialog-1",
            "toolCallId": "call_1",
            "allowed": true,
        }));
        let UiFrame::Decision(ack) = classify(&frame, NONCE) else {
            panic!("expected decision");
        };
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Attach(request_id.clone())
        );
        gate.mark_answered(&request_id, true);
        assert_eq!(gate.on_decision(ack), AckOutcome::Matched);
        assert!(gate.take_ack("call_1", "dialog-1", true));
        assert!(!gate.take_ack("call_1", "dialog-1", true));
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
        notice.input = json!({"path": "/srv/file.txt", "content": "hello"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");
        assert_eq!(payload["input"]["content"], "hello");
        assert!(payload.get("command").is_none());

        notice.tool_name = "edit".into();
        notice.input = json!({
            "path": "/srv/file.txt",
            "edits": [{"oldText": "old", "newText": "new"}],
        });
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["file_path"], "/srv/file.txt");
        assert_eq!(payload["input"]["edits"][0]["oldText"], "old");
        assert_eq!(payload["input"]["edits"][0]["newText"], "new");

        notice.tool_name = "read".into();
        notice.input = json!({"path": "/srv/file.txt"});
        let payload = permission_payload(&notice);
        assert_eq!(payload["input"]["path"], "/srv/file.txt");
        assert!(payload.get("command").is_none());
    }

    #[test]
    fn tightening_denies_before_the_mode_changes() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Attach(request_id.clone())
        );

        let out = gate.tighten();
        assert_eq!(out.closed, vec![request_id.clone()]);
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0]["confirmed"], false);
        // До set_policy гейт ещё в старом режиме: запись файла идёт после кадров.
        assert_eq!(gate.mode(), RunMode::Ask);
        gate.set_policy(RunMode::ReadOnly, 4);
        assert_eq!(gate.mode(), RunMode::ReadOnly);
        assert!(gate.target(&request_id).is_err());
    }

    #[test]
    fn aborting_refuses_late_confirms_and_opens_nothing() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let _ = gate.begin_abort();
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::RefuseCancelled
        );
        assert_eq!(gate.on_notice(&ask_notice("call_2")), NoticeAction::Ignore);
        gate.end_abort();
        assert_eq!(
            gate.on_confirm("call_2", "ui-2", &ask_notice("call_2")),
            ConfirmAction::Unmatched
        );
    }

    #[test]
    fn duplicate_notice_does_not_open_a_second_card() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        assert!(matches!(
            gate.on_notice(&ask_notice("call_1")),
            NoticeAction::Open(_)
        ));
        assert_eq!(
            gate.on_notice(&ask_notice("call_1")),
            NoticeAction::Duplicate
        );
    }

    #[test]
    fn ack_with_another_decision_or_dialog_is_a_mismatch() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(request_id) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&request_id, true);

        let wrong_decision = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: false,
            generation: 3,
            dialog_id: "dialog-1".into(),
        };
        assert_eq!(gate.on_decision(wrong_decision), AckOutcome::Mismatch);
        assert!(!gate.take_ack("call_1", "dialog-1", true));

        let wrong_dialog = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-2".into(),
        };
        assert_eq!(gate.on_decision(wrong_dialog), AckOutcome::Mismatch);
    }

    #[test]
    fn ack_without_an_outstanding_response_is_ignored() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let ack = DecisionAck {
            tool_call_id: "call_1".into(),
            allowed: true,
            generation: 3,
            dialog_id: "dialog-1".into(),
        };
        assert_eq!(gate.on_decision(ack), AckOutcome::Ignored);
        assert!(!gate.take_ack("call_1", "dialog-1", true));
    }

    #[test]
    fn a_confirm_from_an_older_generation_is_refused_after_tightening() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let _ = gate.on_notice(&ask_notice("call_1"));
        gate.set_policy(RunMode::ReadOnly, 4);
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::RefuseStale
        );
    }

    #[test]
    fn a_terminal_request_is_gone_and_a_reused_call_id_opens_a_new_one() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        let NoticeAction::Open(first) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("request must open");
        };
        let _ = gate.on_confirm("call_1", "ui-1", &ask_notice("call_1"));
        gate.mark_answered(&first, true);
        gate.remove(&first);
        assert_eq!(gate.tighten().closed, Vec::<String>::new());
        assert!(gate.target(&first).is_err());

        let NoticeAction::Open(second) = gate.on_notice(&ask_notice("call_1")) else {
            panic!("a reused call id must open a new request");
        };
        assert_ne!(first, second);
    }

    #[test]
    fn confirm_before_the_request_is_answered_with_false() {
        let mut gate = Gate::new(NONCE, RunMode::Ask, 3);
        assert_eq!(
            gate.on_confirm("call_1", "ui-1", &ask_notice("call_1")),
            ConfirmAction::Unmatched
        );
    }
}
