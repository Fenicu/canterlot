//! Настроенные MCP-серверы каждого CLI на машине — только для показа.
//!
//! Конфигурации MCP держат секреты в переменных окружения, заголовках, аргументах и
//! ссылках. Наружу уходят только имя, область, транспорт, имя файла команды, хост
//! удалённого сервера и выключатель: разбор читает ровно эти поля, а не фильтрует
//! готовую запись. Файлы только читаются, размер чтения ограничен.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use canterlot_proto::worker::v1::{McpCliServers, McpServerInfo, McpServersOverview};
use serde_json::Value;

/// Потолок чтения: состояние Claude Code бывает большим, остальные файлы компактны.
const MAX_CLAUDE_STATE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Сколько серверов и проектов вообще рассматривается.
const MAX_SERVERS: usize = 500;
const MAX_PROJECTS: usize = 500;
/// Пределы полей, которые уходят наружу.
const MAX_NAME_CHARS: usize = 128;
const MAX_SCOPE_CHARS: usize = 32;
const MAX_COMMAND_CHARS: usize = 255;
const MAX_HOST_CHARS: usize = 255;

/// Корни пользовательских конфигураций CLI. Пути строятся из окружения и `worker.toml`.
#[derive(Clone, Debug)]
pub struct McpRoots {
    pub claude_state: PathBuf,
    pub codex_config: PathBuf,
    pub opencode_dir: PathBuf,
    pub pi_agent_dir: PathBuf,
    pub claude_executable: Option<PathBuf>,
    pub claude: bool,
    pub codex: bool,
    pub opencode: bool,
    pub pi: bool,
}

impl McpRoots {
    pub fn from_env(
        config: &crate::config::WorkerConfig,
        home: &Path,
        env: &[(OsString, OsString)],
    ) -> Self {
        let get = |key: &str| {
            env.iter()
                .rev()
                .find(|(name, _)| name.to_string_lossy() == key)
                .map(|(_, value)| PathBuf::from(value))
        };
        let claude_state = config
            .claude_code
            .as_ref()
            .and_then(|cfg| cfg.owner_user_config.clone())
            .unwrap_or_else(|| {
                crate::config::claude_user_config_file(
                    home,
                    get("CLAUDE_CONFIG_DIR").as_deref().map(|p| p.as_os_str()),
                )
            });
        let codex_home = config
            .codex
            .as_ref()
            .and_then(|cfg| cfg.owner_home.clone())
            .or_else(|| get("CODEX_HOME"))
            .unwrap_or_else(|| home.join(".codex"));
        let opencode_dir = config
            .opencode
            .as_ref()
            .and_then(|cfg| cfg.owner_config.clone())
            .or_else(|| get("XDG_CONFIG_HOME").map(|dir| dir.join("opencode")))
            .unwrap_or_else(|| home.join(".config/opencode"));
        let pi_agent_dir = config
            .pi
            .as_ref()
            .and_then(|cfg| cfg.agent_dir.clone())
            .or_else(|| get("PI_CODING_AGENT_DIR"))
            .unwrap_or_else(|| home.join(".pi/agent"));
        Self {
            claude_state,
            codex_config: codex_home.join("config.toml"),
            opencode_dir,
            pi_agent_dir,
            claude_executable: config.claude_code.as_ref().map(|c| c.executable.clone()),
            claude: config.claude_code.is_some(),
            codex: config.codex.is_some(),
            opencode: config.opencode.is_some(),
            pi: config.pi.is_some(),
        }
    }

    /// Тестовый шов: включить все CLI без настоящих конфигураций `worker.toml`.
    pub fn all_for_tests(
        claude_state: PathBuf,
        codex_config: PathBuf,
        opencode_dir: PathBuf,
        pi_agent_dir: PathBuf,
    ) -> Self {
        Self {
            claude_state,
            codex_config,
            opencode_dir,
            pi_agent_dir,
            claude_executable: None,
            claude: true,
            codex: true,
            opencode: true,
            pi: true,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Parsed {
    servers: Vec<McpServerInfo>,
    error: &'static str,
    digest: String,
}

fn clean(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

fn read_bytes(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, &'static str> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("file_unreadable"),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "file_unreadable")?;
    if bytes.len() as u64 > limit {
        return Err("file_too_large");
    }
    Ok(Some(bytes))
}

fn object_servers(
    object: Option<&Value>,
    scope: &str,
    out: &mut BTreeMap<String, McpServerInfo>,
    local: bool,
    disabled: &std::collections::HashSet<String>,
) {
    let Some(servers) = object.and_then(Value::as_object) else {
        return;
    };
    for (name, server) in servers.iter().take(MAX_SERVERS) {
        let name = clean(name, MAX_NAME_CHARS);
        if name.is_empty() || !server.is_object() {
            continue;
        }
        // Одно имя один раз: пользовательский сервер важнее локального тёзки.
        if out.contains_key(&name) {
            continue;
        }
        let mut server = info(&name, scope, server, local);
        if disabled.contains(&name) {
            server.enabled = false;
        }
        out.insert(name.clone(), server);
    }
}

fn transport(server: &Value) -> &'static str {
    match server.get("type").and_then(Value::as_str) {
        Some("stdio" | "local") => "stdio",
        Some("sse") => "sse",
        Some("http" | "streamable_http" | "streamable-http" | "remote") => "http",
        _ if server.get("url").is_some() => "http",
        _ => "stdio",
    }
}

fn command_basename(server: &Value) -> String {
    let command = match server.get("command") {
        Some(Value::String(command)) => command.split_whitespace().next().unwrap_or(""),
        Some(Value::Array(parts)) => parts.first().and_then(Value::as_str).unwrap_or(""),
        _ => "",
    };
    Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| clean(name, MAX_COMMAND_CHARS))
        .unwrap_or_default()
}

fn url_host(server: &Value) -> String {
    let Some(url) = server.get("url").and_then(Value::as_str) else {
        return String::new();
    };
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(|host| clean(host, MAX_HOST_CHARS)))
        .unwrap_or_default()
}

fn info(name: &str, scope: &str, server: &Value, local: bool) -> McpServerInfo {
    let transport = transport(server);
    McpServerInfo {
        name: clean(name, MAX_NAME_CHARS),
        scope: clean(if local { "local" } else { scope }, MAX_SCOPE_CHARS),
        transport: transport.into(),
        command: if transport == "stdio" {
            command_basename(server)
        } else {
            String::new()
        },
        host: if transport == "stdio" {
            String::new()
        } else {
            url_host(server)
        },
        env_keys: keys_of(
            server
                .get("env")
                .or_else(|| server.get("environment"))
                .and_then(Value::as_object),
        ),
        header_keys: keys_of(
            server
                .get("headers")
                .or_else(|| server.get("http_headers"))
                .and_then(Value::as_object),
        ),
        // OpenCode выключает сервер полем `disabled: true`, остальные CLI — `enabled: false`.
        needs_auth: server
            .get("oauth")
            .is_some_and(|value| value.as_bool().unwrap_or(true) || value.is_object())
            || server.get("auth").and_then(Value::as_str) == Some("oauth"),
        enabled: match server.get("disabled").and_then(Value::as_bool) {
            Some(disabled) => !disabled,
            None => server
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        },
    }
}

fn keys_of(map: Option<&serde_json::Map<String, Value>>) -> Vec<String> {
    map.map(|map| map.keys().take(32).cloned().collect())
        .unwrap_or_default()
}

fn parsed(mut servers: Vec<McpServerInfo>, error: &'static str) -> Parsed {
    servers.sort_by(|a, b| a.name.cmp(&b.name));
    servers.truncate(MAX_SERVERS);
    let digest = digest_listing(&servers);
    Parsed {
        servers,
        error,
        digest,
    }
}

/// Отпечаток только разрешённого списка, без байтов файла: правка сверяет смысл,
/// а не служебные ключи состояния Claude Code.
fn digest_listing(servers: &[McpServerInfo]) -> String {
    let mut text = String::new();
    for server in servers {
        use std::fmt::Write as _;
        let _ = writeln!(
            text,
            "{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}\x1f{}",
            server.name,
            server.scope,
            server.transport,
            server.command,
            server.host,
            server.enabled,
            server.needs_auth,
            server.env_keys.join(","),
            server.header_keys.join(",")
        );
    }
    digest(text.as_bytes())
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Claude Code: верхний `mcpServers` — пользовательская область, `projects.*.mcpServers`
/// — локальная. Плагины и управляемые серверы в файл не входят и не читаются.
fn read_claude(path: &Path) -> Parsed {
    let bytes = match read_bytes(path, MAX_CLAUDE_STATE_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return parsed(Vec::new(), ""),
        Err(error) => return parsed(Vec::new(), error),
    };
    let result = parsed(Vec::new(), "");
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let mut out = BTreeMap::new();
    object_servers(
        value.get("mcpServers"),
        "user",
        &mut out,
        false,
        &std::collections::HashSet::new(),
    );
    if let Some(projects) = value.get("projects").and_then(Value::as_object) {
        for project in projects.values().take(MAX_PROJECTS) {
            let disabled: std::collections::HashSet<String> = project
                .get("disabledMcpServers")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            object_servers(
                project.get("mcpServers"),
                "local",
                &mut out,
                true,
                &disabled,
            );
        }
    }
    parsed(out.into_values().collect(), "")
}

/// Codex: `$CODEX_HOME/config.toml`, таблица `mcp_servers`. Значения не копируются.
fn read_codex(path: &Path) -> Parsed {
    let bytes = match read_bytes(path, MAX_CONFIG_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return parsed(Vec::new(), ""),
        Err(error) => return parsed(Vec::new(), error),
    };
    let result = parsed(Vec::new(), "");
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let Ok(config) = text.parse::<toml::Table>() else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let Some(servers) = config.get("mcp_servers").and_then(toml::Value::as_table) else {
        return parsed(Vec::new(), "");
    };
    let mut out = Vec::new();
    for (name, server) in servers.iter().take(MAX_SERVERS) {
        let Some(table) = server.as_table() else {
            continue;
        };
        let name = clean(name, MAX_NAME_CHARS);
        if name.is_empty() {
            continue;
        }
        let mut object = serde_json::Map::new();
        if let Some(url) = table.get("url").and_then(toml::Value::as_str) {
            object.insert("url".into(), Value::String(url.into()));
        }
        if let Some(command) = table.get("command").and_then(toml::Value::as_str) {
            object.insert("command".into(), Value::String(command.into()));
        }
        let is_local = table.get("url").is_none();
        if !is_local {
            object.insert("type".into(), Value::String("http".into()));
        }
        if let Some(enabled) = table.get("enabled").and_then(toml::Value::as_bool) {
            object.insert("enabled".into(), Value::Bool(enabled));
        }
        if let Some(auth) = table.get("auth").and_then(toml::Value::as_str) {
            object.insert("auth".into(), Value::String(auth.into()));
        }
        // Ключи env и заголовков нужны форме правки; значения остаются в файле.
        for field in ["env", "http_headers"] {
            if let Some(keys) = table.get(field).and_then(toml::Value::as_table) {
                let mut empty = serde_json::Map::new();
                for key in keys.keys() {
                    empty.insert(key.clone(), Value::String(String::new()));
                }
                object.insert(field.into(), Value::Object(empty));
            }
        }
        out.push(info(&name, "user", &Value::Object(object), false));
    }
    parsed(out, "")
}

/// JSONC без комментариев и висячих запятых: OpenCode принимает `opencode.jsonc`.
pub(crate) fn strip_jsonc(text: &str) -> String {
    // Общий разбор с адаптером: комментарии и висячие запятые.
    crate::adapter::opencode::instructions::strip_jsonc(text)
}

/// OpenCode: `opencode.json` или `opencode.jsonc`, новый вид `mcp.servers` и старый `mcp`.
fn read_opencode(dir: &Path) -> Parsed {
    let mut bytes = None;
    for name in ["opencode.json", "opencode.jsonc"] {
        match read_bytes(&dir.join(name), MAX_CONFIG_BYTES) {
            Ok(Some(value)) => {
                bytes = Some(value);
                break;
            }
            Ok(None) => {}
            Err(error) => return parsed(Vec::new(), error),
        }
    }
    let Some(bytes) = bytes else {
        return parsed(Vec::new(), "");
    };
    let result = parsed(Vec::new(), "");
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let Ok(value) = serde_json::from_str::<Value>(&strip_jsonc(text)) else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let Some(mcp) = value.get("mcp") else {
        return parsed(Vec::new(), "");
    };
    let servers = mcp
        .get("servers")
        .and_then(Value::as_object)
        .or_else(|| mcp.as_object());
    let Some(servers) = servers else {
        return parsed(Vec::new(), "");
    };
    let mut out = Vec::new();
    for (name, server) in servers.iter().take(MAX_SERVERS) {
        if !server.is_object() {
            continue;
        }
        let name = clean(name, MAX_NAME_CHARS);
        if name.is_empty() {
            continue;
        }
        out.push(info(&name, "user", server, false));
    }
    parsed(out, "")
}

/// Pi: `$PI_CODING_AGENT_DIR/mcp.json`, таблица `mcpServers`. Проектный `.pi/mcp.json`
/// не читается: карточка машины показывает пользовательский уровень.
fn read_pi(path: &Path) -> Parsed {
    let bytes = match read_bytes(path, MAX_CONFIG_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return parsed(Vec::new(), ""),
        Err(error) => return parsed(Vec::new(), error),
    };
    let result = parsed(Vec::new(), "");
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Parsed {
            error: "config_invalid",
            ..result
        };
    };
    let mut out = BTreeMap::new();
    object_servers(
        value.get("mcpServers"),
        "user",
        &mut out,
        false,
        &std::collections::HashSet::new(),
    );
    parsed(out.into_values().collect(), "")
}

fn cli(harness: &str, instaled: bool, parsed: Parsed) -> McpCliServers {
    McpCliServers {
        harness: harness.into(),
        installed: instaled,
        source: "config".into(),
        error: parsed.error.into(),
        servers: parsed.servers,
        digest: parsed.digest,
    }
}

/// Собирает отчёт по включённым в `worker.toml` CLI.
pub fn overview(config: &crate::config::WorkerConfig, roots: &McpRoots) -> McpServersOverview {
    let mut clis = Vec::new();
    if roots.claude {
        let installed = config
            .claude_code
            .as_ref()
            .is_some_and(|cfg| crate::adapter::cli_version::resolve(&cfg.executable).is_some());
        clis.push(cli(
            "claude_code",
            installed,
            if installed {
                read_claude(&roots.claude_state)
            } else {
                parsed(Vec::new(), "")
            },
        ));
    }
    if roots.codex {
        let installed = config
            .codex
            .as_ref()
            .is_some_and(|cfg| crate::adapter::cli_version::resolve(&cfg.executable).is_some());
        clis.push(cli(
            "codex",
            installed,
            if installed {
                read_codex(&roots.codex_config)
            } else {
                parsed(Vec::new(), "")
            },
        ));
    }
    if roots.opencode {
        let installed = config
            .opencode
            .as_ref()
            .is_some_and(|cfg| crate::adapter::cli_version::resolve(&cfg.executable).is_some());
        clis.push(cli(
            "opencode",
            installed,
            if installed {
                read_opencode(&roots.opencode_dir)
            } else {
                parsed(Vec::new(), "")
            },
        ));
    }
    if roots.pi {
        let installed = config
            .pi
            .as_ref()
            .is_some_and(|cfg| crate::adapter::cli_version::resolve(&cfg.executable).is_some());
        clis.push(cli(
            "pi",
            installed,
            if installed {
                read_pi(&roots.pi_agent_dir.join("mcp.json"))
            } else {
                parsed(Vec::new(), "")
            },
        ));
    }
    let mut report = McpServersOverview {
        request_id: String::new(),
        clis,
        delegate_defaults: Vec::new(),
    };
    for name in &config.execution.delegate_mcp_servers {
        if !report.delegate_defaults.contains(name) {
            report.delegate_defaults.push(name.clone());
        }
    }
    report
}

/// Включённые имена серверов из отчёта: по ним проверяется переключатель делегатов.
pub fn names(overview: &McpServersOverview) -> Vec<String> {
    let mut out = Vec::new();
    for cli in &overview.clis {
        for server in &cli.servers {
            if !out.contains(&server.name) {
                out.push(server.name.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkerConfig;

    const TOKENS: &[&str] = &[
        "FAKE-ENV-TOKEN-1a2b",
        "FAKE-HEADER-TOKEN-3c4d",
        "FAKE-ARG-TOKEN-5e6f",
        "FAKE-URL-PASSWORD-7a8b",
        "FAKE-QUERY-TOKEN-9c0d",
    ];

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    fn config(paths: &TempPaths) -> WorkerConfig {
        let claude = paths.root.join("claude/sh");
        let codex = paths.root.join("codex/sh");
        let opencode = paths.root.join("opencode/sh");
        let pi = paths.root.join("pi/sh");
        for path in [&claude, &codex, &opencode, &pi] {
            write(path, "#!/bin/sh\n");
        }
        let text = format!(
            r#"
hub_url = "https://hub.example.internal"
ca_cert = "ca.pem"
token_file = "token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/srv/data"
[claude_code]
executable = "{}"
[codex]
executable = "{}"
[opencode]
executable = "{}"
[pi]
executable = "{}"
"#,
            claude.display(),
            codex.display(),
            opencode.display(),
            pi.display()
        );
        toml::from_str(&text).unwrap()
    }

    struct TempPaths {
        root: PathBuf,
    }

    impl TempPaths {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("canterlot-mcp-servers-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }
    }

    impl Drop for TempPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn roots(paths: &TempPaths) -> McpRoots {
        let mut roots = McpRoots::all_for_tests(
            paths.root.join("claude"),
            paths.root.join("codex/config.toml"),
            paths.root.join("opencode"),
            paths.root.join("pi"),
        );
        roots.claude_state = paths.root.join("claude.json");
        roots
    }

    #[test]
    fn serialized_report_contains_no_secret_from_any_config() {
        let paths = TempPaths::new();
        let config = config(&paths);
        write(
            &paths.root.join("claude.json"),
            &format!(
                r#"{{
                  "mcpServers": {{
                    "docs": {{"type": "stdio", "command": "/srv/bin/npx", "args": ["--token", "{}"], "env": {{"API_KEY": "{}"}}}},
                    "remote": {{"type": "http", "url": "https://user:{}@mcp.example.test/v1?token={}", "headers": {{"Authorization": "Bearer {}"}}}}
                  }},
                  "projects": {{"/srv/work": {{"disabledMcpServers": ["local-one"], "mcpServers": {{"local-one": {{"command": "uvx", "args": ["{}"]}}}}}}}}
                }}"#,
                TOKENS[2], TOKENS[0], TOKENS[3], TOKENS[4], TOKENS[1], TOKENS[2]
            ),
        );
        write(
            &paths.root.join("codex/config.toml"),
            &format!(
                r#"
[mcp_servers.docs]
command = "npx"
args = ["--token", "{}"]
env = {{ API_KEY = "{}" }}
[mcp_servers.remote]
url = "https://user:{}@mcp.example.test/v1?token={}"
http_headers = {{ Authorization = "Bearer {}" }}
[mcp_servers.off]
command = "srv"
enabled = false
"#,
                TOKENS[2], TOKENS[0], TOKENS[3], TOKENS[4], TOKENS[1]
            ),
        );
        write(
            &paths.root.join("opencode/opencode.jsonc"),
            &format!(
                r#"{{
                  // перед секретом
                  "mcp": {{"servers": {{
                    "docs": {{"type": "local", "command": ["/srv/bin/npx", "--token", "{}"], "environment": {{"API_KEY": "{}"}}}},
                    "remote": {{"type": "remote", "url": "https://user:{}@mcp.example.test/v1?token={}", "headers": {{"Authorization": "Bearer {}"}}, "enabled": false}}
                  }}}}
                }}"#,
                TOKENS[2], TOKENS[0], TOKENS[3], TOKENS[4], TOKENS[1]
            ),
        );
        write(
            &paths.root.join("pi/mcp.json"),
            &format!(
                r#"{{"mcpServers": {{"docs": {{"command": "npx", "args": ["--token", "{}"], "env": {{"API_KEY": "{}"}}}}, "remote": {{"url": "https://user:{}@mcp.example.test/v1?token={}", "headers": {{"Authorization": "Bearer {}"}}}}}}}}"#,
                TOKENS[2], TOKENS[0], TOKENS[3], TOKENS[4], TOKENS[1]
            ),
        );
        let report = overview(&config, &roots(&paths));
        let json = format!("{report:?}");
        for token in TOKENS {
            assert!(!json.contains(token), "secret leaked: {token}");
        }
        assert!(!json.contains("/srv/bin"), "command path leaked");
        assert!(!json.contains("mcp.example.test/v1"), "url path leaked");
        assert!(!json.contains("Bearer "), "header leaked");

        let claude = report
            .clis
            .iter()
            .find(|c| c.harness == "claude_code")
            .unwrap();
        let docs = claude.servers.iter().find(|s| s.name == "docs").unwrap();
        assert!(docs.env_keys.contains(&"API_KEY".to_owned()));
        assert_eq!(docs.scope, "user");
        assert_eq!(docs.transport, "stdio");
        assert_eq!(docs.command, "npx");
        assert_eq!(docs.host, "");
        let remote = claude.servers.iter().find(|s| s.name == "remote").unwrap();
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.host, "mcp.example.test");
        assert_eq!(
            claude
                .servers
                .iter()
                .find(|s| s.name == "local-one")
                .unwrap()
                .scope,
            "local"
        );
        let codex = report.clis.iter().find(|c| c.harness == "codex").unwrap();
        assert_eq!(
            codex
                .servers
                .iter()
                .find(|s| s.name == "docs")
                .unwrap()
                .env_keys,
            ["API_KEY"]
        );
        assert!(
            !codex
                .servers
                .iter()
                .find(|s| s.name == "off")
                .unwrap()
                .enabled
        );
        assert_eq!(
            codex
                .servers
                .iter()
                .find(|s| s.name == "docs")
                .unwrap()
                .command,
            "npx"
        );
        let opencode = report
            .clis
            .iter()
            .find(|c| c.harness == "opencode")
            .unwrap();
        assert_eq!(
            opencode
                .servers
                .iter()
                .find(|s| s.name == "remote")
                .unwrap()
                .transport,
            "http"
        );
        assert!(
            !opencode
                .servers
                .iter()
                .find(|s| s.name == "remote")
                .unwrap()
                .enabled
        );
        let pi = report.clis.iter().find(|c| c.harness == "pi").unwrap();
        assert_eq!(pi.servers.len(), 2);
    }

    #[test]
    fn read_errors_are_codes_not_paths() {
        let paths = TempPaths::new();
        let config = config(&paths);
        write(&paths.root.join("claude.json"), "not json");
        write(&paths.root.join("codex/config.toml"), "not = [toml");
        write(&paths.root.join("pi/mcp.json"), "not json");
        write(&paths.root.join("opencode/opencode.json"), "not json");
        let report = overview(&config, &roots(&paths));
        for cli in &report.clis {
            assert_eq!(cli.error, "config_invalid", "{}", cli.harness);
            assert!(cli.servers.is_empty());
        }
        let json = format!("{report:?}");
        assert!(!json.contains(paths.root.to_str().unwrap()));
    }

    #[test]
    fn missing_configs_are_empty_and_not_errors() {
        let paths = TempPaths::new();
        let config = config(&paths);
        let report = overview(&config, &roots(&paths));
        assert!(report.clis.iter().all(|cli| cli.error.is_empty()));
        assert!(report.clis.iter().all(|cli| cli.servers.is_empty()));
    }

    #[test]
    fn oversized_file_is_refused_without_reading_it_all() {
        let paths = TempPaths::new();
        let config = config(&paths);
        write(
            &paths.root.join("codex/config.toml"),
            &"#".repeat((MAX_CONFIG_BYTES as usize) + 1),
        );
        let report = overview(&config, &roots(&paths));
        let codex = report.clis.iter().find(|c| c.harness == "codex").unwrap();
        assert_eq!(codex.error, "file_too_large");
    }
}
