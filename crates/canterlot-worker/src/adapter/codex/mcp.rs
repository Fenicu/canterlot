//! MCP canterlot для Codex: флаги запуска, инструкции, статус сервера.

use std::{collections::BTreeMap, ffi::OsString, path::Path};

use crate::adapter::{AdapterEvent, canterlot_mcp};
use serde_json::Value;

/// Потолки снимка статусов: те же, что у сопровождения, чтобы хаб не резал строки.
pub const MAX_STATUS_SERVERS: usize = 64;
pub const MAX_STATUS_NAME_CHARS: usize = 128;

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
/// До подтверждения треда уведомления копятся: app-server может прислать их до
/// `thread/start`/`thread/resume`. После подтверждения публикуется полный снимок;
/// уведомление чужого треда или среды отбрасывается. `reset` забывает процесс и
/// отдаёт пустой снимок, чтобы старые строки не выдавались за текущие.
pub struct McpStatuses {
    pending: Vec<PendingStatus>,
    rows: BTreeMap<String, StatusRow>,
    thread_id: Option<String>,
    confirmed: bool,
}

struct PendingStatus {
    raw: String,
    name: String,
    status: &'static str,
    thread_id: Option<String>,
}

struct StatusRow {
    raw: String,
    status: &'static str,
}

impl McpStatuses {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            rows: BTreeMap::new(),
            thread_id: None,
            confirmed: false,
        }
    }

    /// Разобрать уведомление. До подтверждения — только запомнить; после — отдать
    /// новый полный снимок, если наблюдение принято.
    pub fn note(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        if method != "mcpServer/startupStatus/updated" {
            return None;
        }
        let (raw, name, status, thread_id) = parse_status(params)?;
        if !self.confirmed {
            if self.pending.len() < MAX_STATUS_SERVERS {
                self.pending.push(PendingStatus {
                    raw,
                    name,
                    status,
                    thread_id,
                });
            }
            return None;
        }
        if let Some(thread) = thread_id
            && self.thread_id.as_deref() != Some(thread.as_str())
        {
            return None;
        }
        self.apply(raw, name, status);
        Some(self.snapshot())
    }

    /// Тред подтверждён: применить накопленные уведомления и отдать первый снимок.
    pub fn confirm(
        &mut self,
        thread_id: &str,
    ) -> Vec<canterlot_proto::worker::v1::McpServerStatus> {
        self.confirmed = true;
        self.thread_id = Some(thread_id.to_owned());
        let pending = std::mem::take(&mut self.pending);
        for status in pending {
            if status
                .thread_id
                .as_deref()
                .is_none_or(|thread| thread == thread_id)
            {
                self.apply(status.raw, status.name, status.status);
            }
        }
        self.snapshot()
    }

    /// Процесс закончился или заменяется: забыть его наблюдения. Пустой снимок
    /// нужен, только если прежний уже публиковался.
    pub fn reset(&mut self) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        let published = self.confirmed;
        self.pending.clear();
        self.rows.clear();
        self.thread_id = None;
        self.confirmed = false;
        published.then(Vec::new)
    }

    fn apply(&mut self, raw: String, name: String, status: &'static str) {
        // Хаб ключует строки по имени: разные длинные имена с общим префиксом
        // не должны сливаться в одну строку с чужим статусом.
        if let Some(row) = self.rows.get_mut(&name) {
            if row.raw == raw {
                row.status = status;
            }
            return;
        }
        if self.rows.len() < MAX_STATUS_SERVERS {
            self.rows.insert(name, StatusRow { raw, status });
        }
    }

    fn snapshot(&self) -> Vec<canterlot_proto::worker::v1::McpServerStatus> {
        self.rows
            .iter()
            .map(|(name, row)| canterlot_proto::worker::v1::McpServerStatus {
                name: name.clone(),
                status: row.status.to_owned(),
            })
            .collect()
    }
}

impl Default for McpStatuses {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_status(params: &Value) -> Option<(String, String, &'static str, Option<String>)> {
    let raw = params.get("name")?.as_str()?;
    let name = status_name(raw)?;
    let status = canonical_status(params.get("status")?.as_str()?);
    let thread_id = match params.get("threadId") {
        None | Some(Value::Null) => None,
        Some(Value::String(thread)) if !thread.is_empty() => Some(thread.clone()),
        Some(_) => return None,
    };
    // У среды нет подтверждённой принадлежности этому исполнению.
    match params.get("environmentId") {
        None | Some(Value::Null) => {}
        _ => return None,
    }
    Some((raw.to_owned(), name, status, thread_id))
}

/// Безопасное имя для показа: без управляющих знаков, не длиннее потолка хаба.
fn status_name(raw: &str) -> Option<String> {
    let name: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_STATUS_NAME_CHARS)
        .collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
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

pub fn handle_rpc(msg: &Value) -> canterlot_mcp::mcp::McpAction {
    canterlot_mcp::mcp::handle_rpc_with_provider(msg, ToolSet::LimitsOnly, "codex")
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

    fn note(params: Value) -> Option<Vec<canterlot_proto::worker::v1::McpServerStatus>> {
        let mut statuses = McpStatuses::new();
        statuses.note("mcpServer/startupStatus/updated", &params)
    }

    fn rows(servers: &[canterlot_proto::worker::v1::McpServerStatus]) -> Vec<(&str, &str)> {
        servers
            .iter()
            .map(|server| (server.name.as_str(), server.status.as_str()))
            .collect()
    }

    #[test]
    fn notifications_wait_for_the_owned_thread() {
        let mut statuses = McpStatuses::new();
        assert!(
            statuses
                .note(
                    "mcpServer/startupStatus/updated",
                    &json!({"name": "canterlot", "status": "starting"}),
                )
                .is_none()
        );
        assert!(
            statuses
                .note(
                    "mcpServer/startupStatus/updated",
                    &json!({"name": "canterlot", "status": "ready",
                        "threadId": "thread-main"}),
                )
                .is_none()
        );
        assert!(
            statuses
                .note(
                    "mcpServer/startupStatus/updated",
                    &json!({"name": "foreign", "status": "ready",
                        "threadId": "thread-other"}),
                )
                .is_none()
        );
        assert_eq!(
            rows(&statuses.confirm("thread-main")),
            vec![("canterlot", "connected")]
        );
    }

    #[test]
    fn updates_keep_earlier_names_and_duplicates_collapse() {
        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
        statuses.note(
            "mcpServer/startupStatus/updated",
            &json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
        );
        let first = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "docs", "status": "starting", "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(
            rows(&first),
            vec![("canterlot", "connected"), ("docs", "starting")]
        );
        let second = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "docs", "status": "failed", "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(
            rows(&second),
            vec![("canterlot", "connected"), ("docs", "failed")]
        );
        let duplicate = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(
            rows(&duplicate),
            vec![("canterlot", "connected"), ("docs", "failed")]
        );
    }

    #[test]
    fn foreign_thread_environment_and_malformed_fields_are_dropped() {
        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
        for params in [
            json!({"name": "foreign", "status": "ready", "threadId": "thread-other"}),
            json!({"name": "env", "status": "ready", "threadId": "thread-main",
                "environmentId": "env-1"}),
            json!({"name": "no-status"}),
            json!({"name": "non-string", "status": 1}),
            json!({"name": "", "status": "ready"}),
            json!({"name": "\u{7}", "status": "ready"}),
            json!({"name": "bad-thread", "status": "ready", "threadId": 1}),
        ] {
            assert!(
                statuses
                    .note("mcpServer/startupStatus/updated", &params)
                    .is_none(),
                "{params}"
            );
        }
        assert!(note(json!({"name": "canterlot", "status": "flying"})).is_none());
        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
        let snapshot = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "canterlot", "status": "flying"}),
            )
            .expect("snapshot");
        assert_eq!(rows(&snapshot), vec![("canterlot", "unknown")]);
    }

    #[test]
    fn failure_reasons_and_error_text_never_reach_the_snapshot() {
        let canary = "CANARY-STATUS-TOKEN";
        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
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
    fn names_are_bounded_and_collisions_keep_one_row() {
        let long = "x".repeat(200);
        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
        let first = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": long, "status": "ready", "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(first[0].name.chars().count(), MAX_STATUS_NAME_CHARS);
        let second = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": format!("{long}y"), "status": "failed",
                    "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(rows(&second), vec![(first[0].name.as_str(), "connected")]);

        let mut statuses = McpStatuses::new();
        statuses.confirm("thread-main");
        for index in 0..(MAX_STATUS_SERVERS + 5) {
            statuses.note(
                "mcpServer/startupStatus/updated",
                &json!({"name": format!("server-{index:02}"), "status": "ready",
                    "threadId": "thread-main"}),
            );
        }
        // Повторное наблюдение уже известного имени не теряет остальные строки.
        let snapshot = statuses
            .note(
                "mcpServer/startupStatus/updated",
                &json!({"name": "server-00", "status": "failed", "threadId": "thread-main"}),
            )
            .expect("snapshot");
        assert_eq!(snapshot.len(), MAX_STATUS_SERVERS);
        assert_eq!(snapshot[0].name, "server-00");
        assert_eq!(snapshot[0].status, "failed");
    }

    #[test]
    fn reset_forgets_the_process_and_signals_an_empty_snapshot() {
        let mut statuses = McpStatuses::new();
        assert!(statuses.reset().is_none());
        statuses.confirm("thread-main");
        statuses.note(
            "mcpServer/startupStatus/updated",
            &json!({"name": "canterlot", "status": "ready", "threadId": "thread-main"}),
        );
        assert!(statuses.reset().expect("published").is_empty());
        assert!(
            statuses.confirm("thread-main").is_empty(),
            "the old process names are forgotten"
        );
        assert!(
            statuses
                .note(
                    "mcpServer/startupStatus/updated",
                    &json!({"name": "new", "status": "ready", "threadId": "thread-main"}),
                )
                .is_some()
        );
        assert!(statuses.reset().expect("published").is_empty());
        assert!(
            statuses
                .note(
                    "mcpServer/startupStatus/updated",
                    &json!({"name": "pending", "status": "ready", "threadId": "thread-main"}),
                )
                .is_none(),
            "a new process waits for its own thread"
        );
        assert_eq!(
            rows(&statuses.confirm("thread-main")),
            vec![("pending", "connected")]
        );
    }
}
