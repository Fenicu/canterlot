//! MCP canterlot для Codex: флаги запуска, инструкции, статус сервера.

use std::{collections::BTreeMap, ffi::OsString, path::Path};

use crate::adapter::{AdapterEvent, canterlot_mcp};
use serde_json::Value;

/// Потолок снимка статусов: тот же, что у сопровождения, чтобы хаб не резал строки.
pub const MAX_STATUS_SERVERS: usize = 64;

pub use canterlot_mcp::{
    CODEX_SERVER_INSTRUCTIONS as SERVER_INSTRUCTIONS, ToolSet, limits_tool_text,
};

pub const SERVER_NAME: &str = canterlot_mcp::SERVER_NAME;

const TOOL_TIMEOUT_SEC: u32 = 330;

/// Шесть аргументов `-c mcp_servers.canterlot.*` для `codex app-server`.
/// Таймаут вызова 330 с покрывает `session_wait` (до 300 с) с запасом.
pub fn launch_overrides(relay_exe: &Path, exec_dir: &Path) -> [OsString; 6] {
    [
        "-c".into(),
        format!(
            "mcp_servers.canterlot.command={}",
            super::process::mcp_command_value(relay_exe)
        )
        .into(),
        "-c".into(),
        format!(
            "mcp_servers.canterlot.args={}",
            super::process::mcp_args_value(exec_dir)
        )
        .into(),
        "-c".into(),
        format!("mcp_servers.canterlot.tool_timeout_sec={TOOL_TIMEOUT_SEC}").into(),
    ]
}

/// Секрет сокета для relay: `env` сервера canterlot. Значение видно в командной строке
/// app-server, а `/proc/<pid>/cmdline` читает любой пользователь машины. Чужому uid не
/// помогут права сокета и проверка uid, процессу того же uid вне дерева сопровождения —
/// проверка родства в брокере: на тайну секрета допуск не опирается.
pub fn secret_override(secret: &str) -> [OsString; 2] {
    let mut env = toml::map::Map::new();
    env.insert(
        canterlot_mcp::RELAY_SECRET_ENV.to_owned(),
        toml::Value::String(secret.to_owned()),
    );
    [
        "-c".into(),
        format!("mcp_servers.canterlot.env={}", toml::Value::Table(env)).into(),
    ]
}

/// Действующий конфиг делегированной сессии (`config/read`): включённых серверов нет, кроме
/// canterlot и `allowed` (оставленных в копии конфига), а приложения аккаунта и плагины
/// выключены. Сверка до `thread/start`, ничего не запуская.
pub fn isolated_config(response: &Value, allowed: &[String]) -> bool {
    let config = &response["config"];
    let servers_ok = match config.get("mcp_servers") {
        None | Some(Value::Null) => true,
        Some(Value::Object(servers)) => servers.iter().all(|(name, server)| {
            name == SERVER_NAME
                || allowed.iter().any(|allowed| allowed == name)
                || server.get("enabled").and_then(Value::as_bool) == Some(false)
        }),
        Some(_) => false,
    };
    let off = |feature: &str| config["features"][feature].as_bool() == Some(false);
    servers_ok && off("apps") && off("plugins")
}

/// Уведомление `mcpServer/startupStatus/updated`: сбой canterlot → необязательная диагностика.
pub fn startup_status_event(method: &str, params: &Value) -> Option<AdapterEvent> {
    if method != "mcpServer/startupStatus/updated" {
        return None;
    }
    if params.get("name").and_then(Value::as_str) != Some(SERVER_NAME) {
        return None;
    }
    if params.get("status").and_then(Value::as_str) == Some("failed") {
        return Some(AdapterEvent::Diagnostic {
            kind: "mcp_unavailable",
            event_type: "mcp_unavailable".into(),
            required: false,
            field_names: Vec::new(),
        });
    }
    None
}

/// Наблюдаемые статусы MCP-серверов Codex: снимок по уведомлениям
/// `mcpServer/startupStatus/updated`, а не конфигурация машины.
///
/// До подтверждения треда уведомления копятся по паре «тред + имя»: app-server
/// может прислать их до `thread/start`/`thread/resume`, а повтор обновляет
/// накопленное состояние. После подтверждения публикуется полный снимок;
/// уведомление чужого треда или среды отбрасывается. `reset` забывает процесс и
/// отдаёт пустой снимок, чтобы старые строки не выдавались за текущие.
pub struct McpStatuses {
    pending: Vec<PendingStatus>,
    rows: BTreeMap<String, &'static str>,
    thread_id: Option<String>,
    confirmed: bool,
    /// `None` — все серверы; иначе только точные имена, разрешённые исполнению.
    allowed: Option<Vec<String>>,
    last_published: Option<Vec<canterlot_proto::worker::v1::McpServerStatus>>,
}

struct PendingStatus {
    name: String,
    status: &'static str,
    thread_id: String,
}

impl McpStatuses {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            rows: BTreeMap::new(),
            thread_id: None,
            confirmed: false,
            allowed: None,
            last_published: None,
        }
    }

    /// Ограничить наблюдения точными именами (изолированная сессия). Фильтр
    /// применяется до накопления и до занятия места в снимке.
    pub fn set_allowed(&mut self, allowed: Option<Vec<String>>) {
        self.allowed = allowed.map(|mut names| {
            names.sort();
            names.dedup();
            names
        });
    }

    /// Разобрать уведомление. До подтверждения — только запомнить; после — отдать
    /// новый полный снимок, если состояние действительно изменилось.
    pub fn note(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        if method != "mcpServer/startupStatus/updated" {
            return None;
        }
        let (name, status, thread_id) = parse_status(params)?;
        if !self.allowed_name(&name) {
            return None;
        }
        if !self.confirmed {
            if let Some(pending) = self
                .pending
                .iter_mut()
                .find(|pending| pending.name == name && pending.thread_id == thread_id)
            {
                pending.status = status;
            } else if self.pending.len() < MAX_STATUS_SERVERS {
                self.pending.push(PendingStatus {
                    name,
                    status,
                    thread_id,
                });
            }
            return None;
        }
        if self.thread_id.as_deref() != Some(thread_id.as_str()) || !self.apply(&name, status) {
            return None;
        }
        self.publish()
    }

    /// Тред подтверждён: применить накопленные уведомления и отдать первый снимок.
    pub fn confirm(
        &mut self,
        thread_id: &str,
    ) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        self.confirmed = true;
        self.thread_id = Some(thread_id.to_owned());
        let pending = std::mem::take(&mut self.pending);
        for status in pending {
            if status.thread_id == thread_id {
                self.apply(&status.name, status.status);
            }
        }
        self.publish()
    }

    /// Процесс закончился или заменяется: забыть его наблюдения. Пустой снимок
    /// нужен, только если прежний уже публиковался и был непустым.
    pub fn reset(&mut self) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        self.pending.clear();
        self.rows.clear();
        self.thread_id = None;
        self.confirmed = false;
        if self
            .last_published
            .as_ref()
            .is_some_and(|published| !published.is_empty())
        {
            self.last_published = Some(Vec::new());
            Some(Vec::new())
        } else {
            None
        }
    }

    fn allowed_name(&self, name: &str) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|names| names.iter().any(|allowed| allowed == name))
    }

    fn apply(&mut self, name: &str, status: &'static str) -> bool {
        if let Some(row) = self.rows.get_mut(name) {
            if *row == status {
                return false;
            }
            *row = status;
            return true;
        }
        if self.rows.len() >= MAX_STATUS_SERVERS {
            return false;
        }
        self.rows.insert(name.to_owned(), status);
        true
    }

    fn publish(&mut self) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        let snapshot = self.snapshot();
        if self.last_published.as_ref() == Some(&snapshot) {
            return None;
        }
        self.last_published = Some(snapshot.clone());
        Some(snapshot)
    }

    fn snapshot(&self) -> Vec<canterlot_proto::worker::v1::McpServerStatus> {
        self.rows
            .iter()
            .map(
                |(name, status)| canterlot_proto::worker::v1::McpServerStatus {
                    name: name.clone(),
                    status: status.to_string(),
                },
            )
            .collect()
    }
}

impl Default for McpStatuses {
    fn default() -> Self {
        Self::new()
    }
}

/// Настоящие кадры 0.164 в `subagent_live_*.jsonl` несут `threadId`; без него
/// владелец треда неизвестен, и наблюдение не приписывается исполнению.
fn parse_status(params: &Value) -> Option<(String, &'static str, String)> {
    let name = params.get("name")?.as_str()?;
    if name != SERVER_NAME && !crate::machine::mcp_config::valid_name(name) {
        return None;
    }
    let raw_status = params.get("status")?.as_str()?;
    if raw_status.is_empty() {
        return None;
    }
    let status = canonical_status(raw_status);
    let thread = params.get("threadId")?.as_str()?;
    if !valid_thread_id(thread) {
        return None;
    }
    // У среды нет подтверждённой принадлежности этому исполнению.
    match params.get("environmentId") {
        None | Some(Value::Null) => {}
        _ => return None,
    }
    Some((name.to_owned(), status, thread.to_owned()))
}

fn valid_thread_id(thread: &str) -> bool {
    !thread.is_empty()
        && thread.len() <= 128
        && !thread
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
}

/// Только известные короткие слова; незнакомое — `unknown`, а не успех.
fn canonical_status(raw: &str) -> &'static str {
    match raw {
        "ready" | "connected" | "ok" => "connected",
        "starting" => "starting",
        "failed" | "error" => "failed",
        "needs_auth" | "login" | "unauthorized" => "needs_auth",
        "disconnected" | "stopped" => "disconnected",
        _ => "unknown",
    }
}

pub(super) fn is_todo(item: &Value) -> bool {
    item["type"] == "mcpToolCall" && item["server"] == SERVER_NAME && item["tool"] == "todo_write"
}

pub fn handle_rpc(msg: &Value) -> canterlot_mcp::mcp::McpAction {
    canterlot_mcp::mcp::handle_rpc_with_provider(msg, ToolSet::Codex, "codex")
}

#[cfg(test)]
mod isolation_tests {
    use super::*;
    use serde_json::json;

    fn config(servers: Value, apps: Value, plugins: Value) -> Value {
        json!({"config": {"mcp_servers": servers, "features": {"apps": apps, "plugins": plugins}}})
    }

    fn isolated(servers: Value, apps: Value, plugins: Value) -> bool {
        isolated_config(&config(servers, apps, plugins), &[])
    }

    #[test]
    fn only_canterlot_with_apps_and_plugins_off_passes() {
        let canterlot = json!({"canterlot": {"command": "x", "enabled": true}});
        assert!(isolated(canterlot.clone(), json!(false), json!(false)));
        assert!(isolated(json!({}), json!(false), json!(false)));
        assert!(!isolated(canterlot.clone(), json!(true), json!(false)));
        assert!(!isolated(canterlot.clone(), json!(false), json!(true)));
        // Нет сведений - не доказано: закрыто.
        assert!(!isolated(canterlot, Value::Null, json!(false)));
        assert!(!isolated_config(
            &json!({"config": {"mcp_servers": {}}}),
            &[]
        ));
        assert!(!isolated_config(&json!({}), &[]));
    }

    #[test]
    fn any_other_enabled_server_fails_the_start() {
        let other = json!({"canterlot": {"enabled": true}, "nanokvm": {"command": "x"}});
        assert!(!isolated(other, json!(false), json!(false)));
        let off = json!({"canterlot": {"enabled": true}, "nanokvm": {"enabled": false}});
        assert!(isolated(off, json!(false), json!(false)));
    }

    #[test]
    fn a_kept_delegate_server_passes_and_any_extra_still_fails() {
        let kept = ["context7".to_owned()];
        let with = |servers| config(servers, json!(false), json!(false));
        let ours = json!({"canterlot": {"enabled": true}, "context7": {"url": "u"}});
        assert!(isolated_config(&with(ours.clone()), &kept));
        assert!(!isolated_config(&with(ours), &[]), "not kept, not allowed");
        let extra = json!({"canterlot": {}, "context7": {}, "nanokvm": {"command": "x"}});
        assert!(!isolated_config(&with(extra), &kept));
        // Разрешённый сервер не открывает приложения и плагины.
        let apps = config(json!({"context7": {}}), json!(true), json!(false));
        assert!(!isolated_config(&apps, &kept));
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use serde_json::json;

    fn note(
        statuses: &mut McpStatuses,
        name: &str,
        status: &str,
        thread: &str,
    ) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        statuses.note(
            "mcpServer/startupStatus/updated",
            &json!({"name": name, "status": status, "threadId": thread}),
        )
    }

    fn rows(servers: &[canterlot_proto::worker::v1::McpServerStatus]) -> Vec<(&str, &str)> {
        servers
            .iter()
            .map(|server| (server.name.as_str(), server.status.as_str()))
            .collect()
    }

    #[test]
    fn notifications_wait_for_the_owned_thread_and_coalesce() {
        let mut statuses = McpStatuses::new();
        assert!(note(&mut statuses, "canterlot", "starting", "thread-main").is_none());
        assert!(note(&mut statuses, "canterlot", "ready", "thread-main").is_none());
        assert!(note(&mut statuses, "foreign", "ready", "thread-other").is_none());
        assert_eq!(
            rows(&statuses.confirm("thread-main").expect("first snapshot")),
            vec![("canterlot", "connected")]
        );
        assert!(note(&mut statuses, "canterlot", "failed", "thread-child").is_none());
        assert!(note(&mut statuses, "foreign", "ready", "thread-other").is_none());
        assert!(
            statuses.confirm("thread-main").is_none(),
            "an unchanged snapshot is not repeated"
        );
    }

    #[test]
    fn updates_keep_earlier_names_and_duplicates_do_not_republish() {
        let mut statuses = McpStatuses::new();
        assert!(statuses.confirm("thread-main").expect("initial").is_empty());
        assert_eq!(
            rows(&note(&mut statuses, "canterlot", "ready", "thread-main").expect("snapshot")),
            vec![("canterlot", "connected")]
        );
        assert_eq!(
            rows(&note(&mut statuses, "docs", "starting", "thread-main").expect("snapshot")),
            vec![("canterlot", "connected"), ("docs", "starting")]
        );
        let failed = note(&mut statuses, "docs", "failed", "thread-main").expect("snapshot");
        assert_eq!(
            rows(&failed),
            vec![("canterlot", "connected"), ("docs", "failed")]
        );
        assert!(note(&mut statuses, "docs", "failed", "thread-main").is_none());
        assert!(note(&mut statuses, "canterlot", "ready", "thread-main").is_none());
        assert!(note(&mut statuses, "unknown", "flying", "thread-main").is_some());
        assert!(note(&mut statuses, "unknown", "flying", "thread-main").is_none());
    }

    #[test]
    fn invalid_names_are_dropped_not_transformed() {
        let canary = "https://canary.example/x?token=CANARY";
        let long = "x".repeat(200);
        let mut statuses = McpStatuses::new();
        assert!(statuses.confirm("thread-main").expect("initial").is_empty());
        for name in [
            "canterlot ",
            " canterlot",
            "canterlot\u{7}",
            "canterlot\n",
            "docs ",
            "bad.name",
            "-bad",
            "",
            long.as_str(),
            canary,
        ] {
            assert!(
                note(&mut statuses, name, "ready", "thread-main").is_none(),
                "{name:?}"
            );
        }
        let snapshot = note(&mut statuses, "canterlot", "ready", "thread-main").expect("snapshot");
        assert_eq!(
            rows(&snapshot),
            vec![("canterlot", "connected")],
            "invalid aliases do not create rows"
        );
        let text = format!("{:?}", rows(&snapshot));
        assert!(!text.contains(canary), "{text}");
    }

    #[test]
    fn malformed_or_absent_thread_scope_is_not_owned() {
        let mut statuses = McpStatuses::new();
        for params in [
            json!({"name": "docs", "status": "ready"}),
            json!({"name": "docs", "status": "ready", "threadId": null}),
            json!({"name": "docs", "status": "ready", "threadId": ""}),
            json!({"name": "docs", "status": "ready", "threadId": 1}),
            json!({"name": "docs", "status": "ready", "threadId": "bad thread"}),
            json!({"name": "docs", "status": "ready", "threadId": "x".repeat(200)}),
            json!({"name": "docs", "status": "", "threadId": "thread-main"}),
            json!({"name": "docs", "status": "ready", "threadId": "thread-main",
                "environmentId": "env-1"}),
        ] {
            assert!(
                statuses
                    .note("mcpServer/startupStatus/updated", &params)
                    .is_none(),
                "{params}"
            );
        }
        assert!(
            statuses
                .confirm("thread-main")
                .expect("snapshot")
                .is_empty(),
            "nothing was buffered without an owned thread"
        );
        assert!(note(&mut statuses, "docs", "ready", "thread-main").is_some());
        assert!(note(&mut statuses, "docs", "ready", "thread-main").is_none());
        assert!(note(&mut statuses, "foreign", "ready", "thread-other").is_none());
    }

    #[test]
    fn failure_reasons_and_error_text_never_reach_the_snapshot() {
        let canary = "CANARY-STATUS-TOKEN";
        let mut statuses = McpStatuses::new();
        assert!(statuses.confirm("thread-main").expect("initial").is_empty());
        let snapshot = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "canterlot", "status": "failed",
                    "failureReason": canary, "error": {"message": canary},
                    "message": canary, "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(rows(&snapshot), vec![("canterlot", "failed")]);
        let text = format!("{:?}", rows(&snapshot));
        assert!(!text.contains(canary), "{text}");
    }

    #[test]
    fn pending_coalesces_by_thread_and_name_at_capacity() {
        let mut statuses = McpStatuses::new();
        for index in 0..MAX_STATUS_SERVERS {
            note(
                &mut statuses,
                &format!("server_{index:02}"),
                "starting",
                "thread-main",
            );
        }
        for index in 0..MAX_STATUS_SERVERS {
            note(
                &mut statuses,
                &format!("server_{index:02}"),
                "ready",
                "thread-main",
            );
        }
        // Обновление уже накопленного имени проходит и при заполненном буфере.
        note(&mut statuses, "server_00", "failed", "thread-main");
        // Новое имя сверх потолка не занимает место и не вытесняет известные.
        note(&mut statuses, "server_64", "ready", "thread-main");
        let snapshot = statuses.confirm("thread-main").expect("snapshot");
        assert_eq!(snapshot.len(), MAX_STATUS_SERVERS);
        assert_eq!(snapshot[0].name, "server_00");
        assert_eq!(snapshot[0].status, "failed");
        assert_eq!(snapshot[1].status, "connected");
        assert!(
            snapshot
                .iter()
                .all(|server| server.status != "starting" && server.name != "server_64")
        );
    }

    #[test]
    fn child_frames_do_not_override_the_owned_thread() {
        let mut statuses = McpStatuses::new();
        note(&mut statuses, "codex_apps", "failed", "thread-child");
        note(&mut statuses, "codex_apps", "starting", "thread-main");
        note(&mut statuses, "codex_apps", "ready", "thread-main");
        assert_eq!(
            rows(&statuses.confirm("thread-main").expect("snapshot")),
            vec![("codex_apps", "connected")]
        );
        assert!(note(&mut statuses, "codex_apps", "failed", "thread-child").is_none());
    }

    #[test]
    fn isolation_filters_raw_names_before_the_capacity_slot() {
        let mut statuses = McpStatuses::new();
        statuses.set_allowed(Some(vec![SERVER_NAME.to_owned(), "docs".to_owned()]));
        for index in 0..(MAX_STATUS_SERVERS * 2) {
            note(
                &mut statuses,
                &format!("foreign_{index:02}"),
                "ready",
                "thread-main",
            );
        }
        note(
            &mut statuses,
            "https://canary.example/mcp",
            "ready",
            "thread-main",
        );
        assert!(note(&mut statuses, "canterlot", "ready", "thread-main").is_none());
        assert!(note(&mut statuses, "docs", "ready", "thread-main").is_none());
        assert_eq!(
            rows(&statuses.confirm("thread-main").expect("snapshot")),
            vec![("canterlot", "connected"), ("docs", "connected")]
        );
        assert!(note(&mut statuses, "codex_apps", "ready", "thread-main").is_none());
        assert!(note(&mut statuses, "docs", "failed", "thread-main").is_some());
        assert!(note(&mut statuses, "codex_apps", "failed", "thread-main").is_none());
    }

    #[test]
    fn reset_forgets_the_process_and_does_not_republish_empty() {
        let mut statuses = McpStatuses::new();
        assert!(statuses.reset().is_none());
        assert!(statuses.confirm("thread-main").expect("initial").is_empty());
        assert!(
            statuses.reset().is_none(),
            "an empty snapshot is not repeated"
        );
        assert!(statuses.confirm("thread-main").is_none());
        assert!(note(&mut statuses, "canterlot", "ready", "thread-main").is_some());
        assert!(statuses.reset().expect("cleared").is_empty());
        assert!(statuses.reset().is_none());
        assert!(
            note(&mut statuses, "new", "ready", "thread-main").is_none(),
            "a new process waits for its own thread"
        );
        assert_eq!(
            rows(&statuses.confirm("thread-main").expect("new snapshot")),
            vec![("new", "connected")],
            "the old process names are forgotten"
        );
    }
}
