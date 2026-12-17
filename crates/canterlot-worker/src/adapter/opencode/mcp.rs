//! MCP canterlot для OpenCode: слой конфигурации и ожидание готовности.

use super::version::LayerPolicy;
use crate::adapter::canterlot_mcp;
use crate::machine::mcp_config;
use canterlot_proto::worker::v1::McpServerStatus;
use serde_json::{Value, json};
use std::path::Path;

pub const SERVER_NAME: &str = canterlot_mcp::SERVER_NAME;

/// Потолки снимка: те же, что у сопровождения и хаба.
pub const MAX_STATUS_SERVERS: usize = 64;
pub const MAX_STATUS_NAME_CHARS: usize = 128;

/// Встроенные плагины OpenCode, которые нельзя запускать на общей базе canterlot.
///
/// `opencode.fork-notice` на 2.4.6 сам заводит ход в форке: первый обычный ввод даёт
/// два запроса к модели, и в первом нет вопроса владельца. `opencode.goal` при старте
/// процесса считает активные цели прошлого процесса брошенными и ставит их на паузу,
/// хотя та же база обслуживает живой сервер владельца. Оба выключаются штатной
/// директивой `plugins` в слое конфигурации; проверено на 2.4.1 и 2.4.6.
pub const SIDE_EFFECT_PLUGINS: [&str; 2] = ["opencode.fork-notice", "opencode.goal"];

/// Встроенный плагин 2.6.0: создаёт независимые сессии и шлёт в них ввод в обход
/// диспетчера canterlot. Выключается только явным удалением в штатном слое.
pub const CROSS_SESSION_PLUGIN: &str = "opencode.tool.cross-session";

fn plugin_removals(policy: LayerPolicy) -> Vec<String> {
    let mut ids: Vec<&str> = SIDE_EFFECT_PLUGINS.to_vec();
    if policy.suppresses_cross_session() {
        ids.push(CROSS_SESSION_PLUGIN);
    }
    ids.into_iter().map(|id| format!("-{id}")).collect()
}

/// Слой конфигурации без MCP для коротких проб. До 2.4.1 его нет; на 2.4.1–2.5.x
/// остаётся ровно прежний список плагинов; с 2.6.0 добавляется cross-session и глубина 1.
pub fn probe_config_content(policy: LayerPolicy) -> Option<String> {
    if !policy.suppresses_side_effect_plugins() {
        return None;
    }
    let mut content = json!({"plugins": plugin_removals(policy)});
    if policy.suppresses_cross_session() {
        content["experimental"] = json!({"subagent_depth": 1});
    }
    Some(content.to_string())
}

/// Значение `OPENCODE_CONFIG_CONTENT`. `codemode: false` обязателен: иначе инструмент
/// доступен только изнутри `execute`. `relay_secret` уходит relay в окружении.
/// `policy` задаёт версионный слой плагинов и глубины, не трогая relay и остальные поля.
pub fn config_content(
    relay_exe: &Path,
    exec_dir: &Path,
    relay_secret: Option<&str>,
    policy: LayerPolicy,
    dil_hint: bool,
    inline_hint: bool,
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
    if policy.suppresses_cross_session() {
        content["experimental"]["subagent_depth"] = json!(1);
    }
    if policy.suppresses_side_effect_plugins() {
        content["plugins"] = plugin_removals(policy).into();
    }
    if dil_hint || inline_hint {
        // Только этот ключ: остальные поля слоя и политика каталогов не тронуты,
        // записи `instructions` разных документов OpenCode объединяет. Порядок тот же,
        // что у текстовых адаптеров: сначала DIL, затем подсказка следующего сообщения.
        let mut files = Vec::new();
        if dil_hint {
            files.push(crate::adapter::dil_guidance::hint_path(exec_dir));
        }
        if inline_hint {
            files.push(crate::adapter::inline_next_guidance::hint_path(exec_dir));
        }
        content["instructions"] = json!(
            files
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
        );
    }
    content.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpState {
    Pending,
    Connected,
    Failed,
}

/// Готовность обязательных серверов `GET /api/mcp`: только доказанный `connected`
/// каждого имени; `pending` и отсутствие записи ждём в пределах срока, а негодную
/// форму и отказ называем сразу.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequiredState {
    Connected,
    Pending,
    Failed,
}

pub fn required_state(list: &Value, required: &[String]) -> RequiredState {
    if required.is_empty() {
        return RequiredState::Connected;
    }
    let Some(data) = list.get("data").and_then(Value::as_array) else {
        return RequiredState::Failed;
    };
    let mut pending = false;
    for name in required {
        let mut found = None;
        for server in data {
            match server.get("name").and_then(Value::as_str) {
                Some(found_name) if found_name == name => {
                    if found.is_some() {
                        return RequiredState::Failed;
                    }
                    found = Some(server);
                }
                _ => {}
            }
        }
        let Some(server) = found else {
            pending = true;
            continue;
        };
        let Some(status) = server.pointer("/status/status").and_then(Value::as_str) else {
            return RequiredState::Failed;
        };
        match status {
            "connected" => {}
            "pending" | "starting" => pending = true,
            _ => return RequiredState::Failed,
        }
    }
    if pending {
        RequiredState::Pending
    } else {
        RequiredState::Connected
    }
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

/// Полный снимок наблюдаемых серверов из `GET /api/mcp`. `None` — форма ответа
/// неизвестна: старый снимок нельзя выдать за новый.
///
/// Имя проверяется до потолка и без обрезки: иначе два длинных имени с общим
/// префиксом слились бы в чужую строку. В изолированной сессии чужие и выключенные
/// строки отбрасываются до потолка, чтобы в карточку не попали чужие подробности.
pub fn snapshot(list: &Value, isolate: bool, allowed: &[String]) -> Option<Vec<McpServerStatus>> {
    let data = list.get("data")?.as_array()?;
    let mut rows = Vec::new();
    for server in data {
        let Some(raw) = server.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = status_name(raw) else {
            continue;
        };
        let status = status_of(server);
        if isolate {
            if name != SERVER_NAME && !allowed.iter().any(|allowed| allowed == &name) {
                continue;
            }
            if server.pointer("/status/status").and_then(Value::as_str) == Some("disabled") {
                continue;
            }
        }
        if rows.iter().any(|row: &McpServerStatus| row.name == name) {
            continue;
        }
        if rows.len() == MAX_STATUS_SERVERS {
            break;
        }
        rows.push(McpServerStatus {
            name,
            status: status.into(),
        });
    }
    Some(rows)
}

/// `mcp.status.changed` этой локации для поддерживаемого имени сервера. Событие
/// другого процесса или каталога не повод перечитывать наш список.
pub fn is_our_status_change(event: &Value, workdir: &Path) -> bool {
    if event.get("type").and_then(Value::as_str) != Some("mcp.status.changed") {
        return false;
    }
    let Some(directory) = event.pointer("/location/directory").and_then(Value::as_str) else {
        return false;
    };
    if Path::new(directory) != workdir {
        return false;
    }
    event
        .pointer("/data/server")
        .and_then(Value::as_str)
        .is_some_and(status_name_supported)
}

/// Имя, которое может быть строкой снимка: имя CLI или зарезервированный canterlot.
fn status_name(raw: &str) -> Option<String> {
    status_name_supported(raw).then(|| raw.to_owned())
}

fn status_name_supported(raw: &str) -> bool {
    raw == SERVER_NAME
        || raw.len() <= MAX_STATUS_NAME_CHARS
            && mcp_config::valid_name(raw)
            && !raw.chars().any(char::is_control)
}

/// Только известные короткие слова. Незнакомое — `unknown`, а не успех; `error`
/// и текст отказа остаются у CLI.
fn status_of(server: &Value) -> &'static str {
    let Some(raw) = server.pointer("/status/status").and_then(Value::as_str) else {
        return "unknown";
    };
    match raw {
        "connected" | "ready" | "ok" => "connected",
        "starting" | "pending" => "starting",
        "failed" | "error" => "failed",
        "needs_auth" | "login" | "unauthorized" => "needs_auth",
        "disconnected" | "stopped" | "disabled" => "disconnected",
        _ => "unknown",
    }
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
            LayerPolicy::SideEffects,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(
            content["plugins"],
            json!(["-opencode.fork-notice", "-opencode.goal"])
        );
        assert_eq!(content["experimental"], json!({"todo": true}));
        assert!(
            content["experimental"].get("console_watches").is_none(),
            "managed layer must not enable Console watches"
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
            LayerPolicy::Pre241,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(content["experimental"], json!({"todo": true}));
        assert!(content.get("plugins").is_none());
        assert!(
            content.get("instructions").is_none(),
            "no hint without the flag"
        );
        assert!(content.get("mcp").is_some());
    }

    #[test]
    fn execution_layer_suppresses_unmanaged_cross_session_and_retains_depth() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            Some("secret"),
            LayerPolicy::CrossSession,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(
            content["plugins"],
            json!([
                "-opencode.fork-notice",
                "-opencode.goal",
                "-opencode.tool.cross-session"
            ])
        );
        assert_eq!(
            content["experimental"],
            json!({"todo": true, "subagent_depth": 1})
        );
        assert!(
            content["experimental"].get("session_tools").is_none(),
            "deprecated session_tools flag must not be used"
        );
        assert!(
            content["experimental"].get("console_watches").is_none(),
            "managed layer must not enable Console watches"
        );
        assert_eq!(
            content["mcp"]["servers"][SERVER_NAME]["environment"][canterlot_mcp::RELAY_SECRET_ENV],
            "secret"
        );
        assert_eq!(content["mcp"]["servers"][SERVER_NAME]["codemode"], false);
    }

    #[test]
    fn old_version_layer_does_not_get_new_260_keys() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            LayerPolicy::Pre241,
            false,
            false,
        ))
        .unwrap();
        assert!(content.get("plugins").is_none());
        assert_eq!(
            content["experimental"],
            json!({"todo": true}),
            "pre-2.4.1 layer must keep its old shape"
        );
    }

    #[test]
    fn execution_layer_lists_the_dil_guidance_file_when_asked() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            LayerPolicy::Pre241,
            true,
            false,
        ))
        .unwrap();
        assert_eq!(
            content["instructions"],
            json!(["/srv/execution/dil-guidance.md"])
        );
        assert!(content.get("mcp").is_some(), "the relay layer stays");
    }

    #[test]
    fn probe_layer_keeps_exact_old_shape_on_side_effect_versions() {
        let raw = probe_config_content(LayerPolicy::SideEffects).unwrap();
        let content: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            content,
            json!({"plugins": ["-opencode.fork-notice", "-opencode.goal"]})
        );
    }

    #[test]
    fn probe_layer_suppresses_unmanaged_cross_session_and_retains_depth() {
        let raw = probe_config_content(LayerPolicy::CrossSession).unwrap();
        let content: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            content,
            json!({
                "plugins": [
                    "-opencode.fork-notice",
                    "-opencode.goal",
                    "-opencode.tool.cross-session"
                ],
                "experimental": {"subagent_depth": 1}
            })
        );
        assert!(
            content
                .get("experimental")
                .and_then(|experimental| experimental.get("session_tools"))
                .is_none(),
            "deprecated session_tools flag must not be used"
        );
        assert!(content.get("mcp").is_none(), "probe carries no MCP");
    }

    #[test]
    fn probe_layer_is_absent_before_2_4_1() {
        assert!(probe_config_content(LayerPolicy::Pre241).is_none());
    }

    #[test]
    fn execution_layer_keeps_dil_first_and_appends_the_inline_next_guidance() {
        let content: Value = serde_json::from_str(&config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            LayerPolicy::Pre241,
            true,
            true,
        ))
        .unwrap();
        assert_eq!(
            content["instructions"],
            json!([
                "/srv/execution/dil-guidance.md",
                "/srv/execution/inline-next-guidance.md"
            ])
        );
        // Выключенная подсказка оставляет байты слоя прежними.
        let off = config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            LayerPolicy::Pre241,
            false,
            false,
        );
        let dil = config_content(
            Path::new("/opt/relay"),
            Path::new("/srv/execution"),
            None,
            LayerPolicy::Pre241,
            true,
            false,
        );
        assert!(!off.contains("inline-next-guidance"), "{off}");
        assert!(!dil.contains("inline-next-guidance"), "{dil}");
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
    fn required_state_accepts_only_documented_connected() {
        let required = vec!["docs".to_owned()];
        let status = |value: &str| json!({"data": [{"name": "docs", "status": {"status": value}}]});
        assert_eq!(
            required_state(&status("connected"), &required),
            RequiredState::Connected
        );
        assert_eq!(
            required_state(&status("pending"), &required),
            RequiredState::Pending
        );
        // ready/ok — только отображаемые синонимы снимка, не доказательство для допуска.
        for not_proof in [
            "failed",
            "error",
            "disconnected",
            "needs_auth",
            "ready",
            "ok",
            "unknown",
        ] {
            assert_eq!(
                required_state(&status(not_proof), &required),
                RequiredState::Failed,
                "{not_proof} must not authorize a required server"
            );
        }
        assert_eq!(
            required_state(
                &json!({"data": [
                    {"name": "docs", "status": {"status": "connected"}},
                    {"name": "docs", "status": {"status": "connected"}},
                ]}),
                &required,
            ),
            RequiredState::Failed,
            "duplicate rows are ambiguous"
        );
        assert_eq!(
            required_state(
                &json!({"data": [{"name": "other", "status": {"status": "connected"}}]}),
                &required,
            ),
            RequiredState::Pending,
            "missing server is waited for"
        );
        for malformed in [
            json!({"servers": []}),
            json!({"data": {}}),
            json!({"data": [{"name": "docs"}]}),
            json!({"data": [{"name": "docs", "status": {}}]}),
            json!({"data": [{"name": "docs", "status": {"status": 1}}]}),
        ] {
            assert_eq!(
                required_state(&malformed, &required),
                RequiredState::Failed,
                "{malformed:?}"
            );
        }
        let both = vec!["one".to_owned(), "two".to_owned()];
        assert_eq!(
            required_state(
                &json!({"data": [
                    {"name": "one", "status": {"status": "connected"}},
                    {"name": "two", "status": {"status": "pending"}},
                ]}),
                &both,
            ),
            RequiredState::Pending
        );
        assert_eq!(
            required_state(
                &json!({"data": [
                    {"name": "one", "status": {"status": "connected"}},
                    {"name": "two", "status": {"status": "failed"}},
                ]}),
                &both,
            ),
            RequiredState::Failed
        );
        assert_eq!(
            required_state(&json!({"data": []}), &[]),
            RequiredState::Connected
        );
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

    fn server(name: &str, status: &str) -> Value {
        json!({"name": name, "status": {"status": status}})
    }

    fn rows(servers: &[McpServerStatus]) -> Vec<(&str, &str)> {
        servers
            .iter()
            .map(|server| (server.name.as_str(), server.status.as_str()))
            .collect()
    }

    #[test]
    fn snapshot_keeps_supported_names_and_drops_duplicates() {
        let long = "x".repeat(MAX_STATUS_NAME_CHARS + 1);
        let list = json!({"data": [
            server("canterlot", "connected"),
            server("context7", "pending"),
            server("bad name", "connected"),
            server("bad:name", "connected"),
            server(&long, "connected"),
            server("", "connected"),
            server("-bad", "connected"),
            server("canterlot", "failed"),
        ]});
        let servers = snapshot(&list, false, &[]).unwrap();
        assert_eq!(
            rows(&servers),
            [("canterlot", "connected"), ("context7", "starting")]
        );
    }

    #[test]
    fn snapshot_caps_after_filtering_valid_rows() {
        let mut data = vec![server("canterlot", "connected")];
        for index in 0..70 {
            data.push(server(&format!("srv-{index}"), "connected"));
        }
        let servers = snapshot(&json!({"data": data}), false, &[]).unwrap();
        assert_eq!(servers.len(), MAX_STATUS_SERVERS);
        assert_eq!(servers[0].name, "canterlot");
        assert_eq!(servers[MAX_STATUS_SERVERS - 1].name, "srv-62");
    }

    #[test]
    fn isolated_snapshot_hides_foreign_and_disabled_rows() {
        let list = json!({"data": [
            server("canterlot", "connected"),
            server("context7", "pending"),
            server("nanokvm", "connected"),
            server("context7", "disabled"),
        ]});
        let allowed = ["context7".to_owned()];
        let servers = snapshot(&list, true, &allowed).unwrap();
        assert_eq!(
            rows(&servers),
            [("canterlot", "connected"), ("context7", "starting")]
        );
    }

    #[test]
    fn unknown_status_is_not_success_and_error_text_stays_out() {
        let list = json!({"data": [
            {"name": "canterlot", "status": {"status": "failed", "error": "secret"}},
            {"name": "odd", "status": {"status": "weird"}},
            {"name": "missing", "status": {}},
            {"name": "legacy", "status": "connected"},
        ]});
        let servers = snapshot(&list, false, &[]).unwrap();
        assert_eq!(
            rows(&servers),
            [
                ("canterlot", "failed"),
                ("odd", "unknown"),
                ("missing", "unknown"),
                ("legacy", "unknown"),
            ]
        );
        assert!(!format!("{servers:?}").contains("secret"));
    }

    #[test]
    fn unknown_response_shape_is_not_a_snapshot() {
        assert!(snapshot(&json!({"servers": []}), false, &[]).is_none());
        assert!(snapshot(&json!({"data": {}}), false, &[]).is_none());
        assert!(snapshot(&json!([]), false, &[]).is_none());
        assert_eq!(
            snapshot(&json!({"data": []}), false, &[]).unwrap(),
            Vec::<McpServerStatus>::new()
        );
    }

    #[test]
    fn a_status_change_counts_only_for_our_location_and_supported_name() {
        let workdir = Path::new("/srv/execution");
        let event = |directory: &str, server: &str| {
            json!({"type": "mcp.status.changed",
                "location": {"directory": directory},
                "data": {"server": server}})
        };
        assert!(is_our_status_change(
            &event("/srv/execution", "canterlot"),
            workdir
        ));
        assert!(is_our_status_change(
            &event("/srv/execution", "context7"),
            workdir
        ));
        assert!(!is_our_status_change(
            &event("/srv/other", "canterlot"),
            workdir
        ));
        assert!(!is_our_status_change(
            &json!({"type": "mcp.status.changed", "data": {"server": "canterlot"}}),
            workdir
        ));
        assert!(!is_our_status_change(
            &event("/srv/execution", "bad name"),
            workdir
        ));
        assert!(!is_our_status_change(
            &json!({"type": "mcp.tools.changed",
                "location": {"directory": "/srv/execution"},
                "data": {"server": "canterlot"}}),
            workdir
        ));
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
