//! MCP canterlot для OpenCode: слой конфигурации и ожидание готовности.

use crate::adapter::canterlot_mcp;
use serde_json::{Value, json};
use std::path::Path;

pub const SERVER_NAME: &str = canterlot_mcp::SERVER_NAME;

/// Встроенные плагины OpenCode, которые нельзя запускать на общей базе canterlot.
///
/// `opencode.fork-notice` на 2.4.6 сам заводит ход в форке: первый обычный ввод даёт
/// два запроса к модели, и в первом нет вопроса владельца. `opencode.goal` при старте
/// процесса считает активные цели прошлого процесса брошенными и ставит их на паузу,
/// хотя та же база обслуживает живой сервер владельца. Оба выключаются штатной
/// директивой `plugins` в слое конфигурации; проверено на 2.4.1 и 2.4.6.
pub const SIDE_EFFECT_PLUGINS: [&str; 2] = ["opencode.fork-notice", "opencode.goal"];

fn plugin_removals() -> Vec<String> {
    SIDE_EFFECT_PLUGINS
        .iter()
        .map(|id| format!("-{id}"))
        .collect()
}

/// Слой конфигурации без MCP: он нужен пробам, которые запускают сервер на той же
/// базе, но не обслуживают исполнение.
pub fn probe_config_content() -> String {
    json!({"plugins": plugin_removals()}).to_string()
}

/// Значение `OPENCODE_CONFIG_CONTENT`. `codemode: false` обязателен: иначе инструмент
/// доступен только изнутри `execute`. `relay_secret` уходит relay в окружении.
/// `suppress_side_effects` добавляет выключение [`SIDE_EFFECT_PLUGINS`], не трогая
/// остальные поля слоя.
pub fn config_content(
    relay_exe: &Path,
    exec_dir: &Path,
    relay_secret: Option<&str>,
    suppress_side_effects: bool,
) -> String {
    let environment: serde_json::Map<String, Value> = relay_secret
        .map(|secret| (canterlot_mcp::RELAY_SECRET_ENV.to_owned(), secret.into()))
        .into_iter()
        .collect();
    let mut content = json!({
        "update": "disable",
        "share": "disabled",
        "snapshots": false,
        "experimental": {"todo": true},
        "mcp": {"servers": {SERVER_NAME: {
            "type": "local",
            "command": [
                relay_exe.to_string_lossy(),
                "mcp-relay",
                "--socket",
                exec_dir.join("mcp.sock").to_string_lossy(),
            ],
            "environment": environment,
            "codemode": false,
        }}},
    });
    if suppress_side_effects {
        content["plugins"] = plugin_removals().into();
    }
    content.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpState {
    Pending,
    Connected,
    Failed,
}

/// Статус canterlot в ответе `GET /api/mcp`; сразу после старта списка может не быть.
pub fn state_of(list: &Value) -> McpState {
    let status = list
        .get("data")
        .and_then(Value::as_array)
        .and_then(|servers| {
            servers
                .iter()
                .find(|server| server.get("name").and_then(Value::as_str) == Some(SERVER_NAME))
        })
        .and_then(|server| server.pointer("/status/status"))
        .and_then(Value::as_str);
    match status {
        Some("connected") => McpState::Connected,
        Some("pending") | None => McpState::Pending,
        Some(_) => McpState::Failed,
    }
}

/// Другие включённые серверы в ответе `GET /api/mcp`, кроме canterlot и `allowed` (оставленных
/// в копиях конфигурации): делегированная сессия их иметь не должна.
pub fn has_foreign_server(list: &Value, allowed: &[String]) -> bool {
    list.get("data")
        .and_then(Value::as_array)
        .is_some_and(|servers| {
            servers.iter().any(|server| {
                let name = server.get("name").and_then(Value::as_str);
                name != Some(SERVER_NAME)
                    && !name.is_some_and(|name| allowed.iter().any(|allowed| allowed == name))
                    && server.pointer("/status/status").and_then(Value::as_str) != Some("disabled")
            })
        })
}

/// Сам canterlot в списке: только такой ответ подтверждает, что список настоящий и уже собран.
/// Сразу после старта он бывает пуст, а `has_foreign_server` на незнакомой форме молчит.
pub fn lists_own_server(list: &Value) -> bool {
    list.get("data")
        .and_then(Value::as_array)
        .is_some_and(|servers| {
            servers
                .iter()
                .any(|server| server.get("name").and_then(Value::as_str) == Some(SERVER_NAME))
        })
}

/// Чужой включённый сервер ещё запускается. С 2.4.1 локальный сервер доходит до
/// `connected` секундами: старт ждёт его в пределах срока, иначе первый ход не
/// увидел бы его инструменты. Отказ, `disabled` и оставленные делегату старт не держат.
pub fn has_pending_foreign(list: &Value, allowed: &[String]) -> bool {
    list.get("data")
        .and_then(Value::as_array)
        .is_some_and(|servers| {
            servers.iter().any(|server| {
                let name = server.get("name").and_then(Value::as_str);
                name != Some(SERVER_NAME)
                    && !name.is_some_and(|name| allowed.iter().any(|allowed| allowed == name))
                    && server.pointer("/status/status").and_then(Value::as_str) == Some("pending")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn execution_layer_suppresses_side_effect_plugins_and_keeps_the_relay_secret() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            Some("secret"),
            true,
        ))
        .unwrap();
        assert_eq!(
            content["plugins"],
            json!(["-opencode.fork-notice", "-opencode.goal"])
        );
        assert_eq!(
            content["mcp"]["servers"][SERVER_NAME]["environment"][canterlot_mcp::RELAY_SECRET_ENV],
            "secret"
        );
        assert_eq!(content["mcp"]["servers"][SERVER_NAME]["codemode"], false);
    }

    #[test]
    fn execution_layer_leaves_old_versions_without_the_plugin_key() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            false,
        ))
        .unwrap();
        assert!(content.get("plugins").is_none());
        assert!(content.get("mcp").is_some());
    }

    #[test]
    fn probe_layer_has_only_the_plugin_removals() {
        let content: Value = serde_json::from_str(&probe_config_content()).unwrap();
        assert_eq!(
            content,
            json!({"plugins": ["-opencode.fork-notice", "-opencode.goal"]})
        );
    }

    #[test]
    fn status_of_canterlot_is_found_by_name() {
        let list = |name: &str, status: &str| json!({"data": [{"name": name, "status": {"status": status}}]});
        assert_eq!(
            state_of(&list("canterlot", "connected")),
            McpState::Connected
        );
        assert_eq!(state_of(&list("canterlot", "pending")), McpState::Pending);
        assert_eq!(state_of(&list("canterlot", "failed")), McpState::Failed);
        assert_eq!(state_of(&list("canterlot", "needs_auth")), McpState::Failed);
        assert_eq!(state_of(&list("other", "connected")), McpState::Pending);
        assert_eq!(state_of(&json!({"data": []})), McpState::Pending);
    }

    #[test]
    fn only_a_list_with_canterlot_counts_as_proof() {
        let own = json!({"name": "canterlot", "status": {"status": "pending"}});
        assert!(lists_own_server(&json!({"data": [own]})));
        assert!(!lists_own_server(&json!({"data": []})));
        assert!(!lists_own_server(&json!({"data": {"canterlot": {}}})));
        assert!(!lists_own_server(&json!({"servers": [own]})));
        assert!(!lists_own_server(&json!([])));
    }

    fn has_foreign_server_none(list: &Value) -> bool {
        has_foreign_server(list, &[])
    }

    #[test]
    fn a_kept_delegate_server_is_not_foreign_but_anything_else_is() {
        let list = |entries: &[&str]| json!({"data": entries.iter().map(|name| json!({"name": name, "status": {"status": "connected"}})).collect::<Vec<_>>()});
        let kept = ["context7".to_owned()];
        assert!(!has_foreign_server(
            &list(&["canterlot", "context7"]),
            &kept
        ));
        assert!(has_foreign_server(&list(&["canterlot", "context7"]), &[]));
        assert!(has_foreign_server(
            &list(&["canterlot", "context7", "nanokvm"]),
            &kept
        ));
        // Запись без имени проверить нельзя: чужая.
        assert!(has_foreign_server(
            &json!({"data": [{"status": {"status": "connected"}}]}),
            &kept
        ));
    }

    #[test]
    fn foreign_enabled_servers_are_found_by_name() {
        let list = |entries: &[(&str, &str)]| json!({"data": entries.iter().map(|(name, status)| json!({"name": name, "status": {"status": status}})).collect::<Vec<_>>()});
        assert!(!has_foreign_server_none(&list(&[(
            "canterlot",
            "connected"
        )])));
        assert!(!has_foreign_server_none(&json!({"data": []})));
        assert!(has_foreign_server_none(&list(&[
            ("canterlot", "connected"),
            ("nanokvm", "pending")
        ])));
        assert!(has_foreign_server_none(&list(&[("nanokvm", "failed")])));
        assert!(!has_foreign_server_none(&list(&[
            ("canterlot", "connected"),
            ("nanokvm", "disabled")
        ])));
    }

    fn has_pending_foreign_none(list: &Value) -> bool {
        has_pending_foreign(list, &[])
    }

    #[test]
    fn only_a_pending_foreign_server_holds_the_start() {
        let list = |entries: &[(&str, &str)]| json!({"data": entries.iter().map(|(name, status)| json!({"name": name, "status": {"status": status}})).collect::<Vec<_>>()});
        // 2.4.1 запускает локальные серверы секундами: `pending` ждёт срока.
        assert!(has_pending_foreign_none(&list(&[
            ("canterlot", "connected"),
            ("ask", "pending")
        ])));
        // Всё остальное старт не держит: отказ, выключенный и свой сервер.
        assert!(!has_pending_foreign_none(&list(&[
            ("canterlot", "connected"),
            ("ask", "connected")
        ])));
        assert!(!has_pending_foreign_none(&list(&[
            ("canterlot", "connected"),
            ("ask", "failed")
        ])));
        assert!(!has_pending_foreign_none(&list(&[
            ("canterlot", "connected"),
            ("ask", "disabled")
        ])));
        assert!(!has_pending_foreign_none(&list(&[(
            "canterlot",
            "connected"
        )])));
        assert!(!has_pending_foreign_none(&json!({"data": []})));
        // Оставленный делегату сервер не чужой.
        assert!(!has_pending_foreign(
            &list(&[("canterlot", "connected"), ("ask", "pending")]),
            &["ask".to_owned()],
        ));
    }
}
