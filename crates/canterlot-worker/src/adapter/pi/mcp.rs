//! Сгенерированный `mcp.json` каталога агента Pi.
//!
//! Свой сервер `canterlot` ведёт в relay исполнения; секрет сокета лежит здесь
//! литералом, а не в окружении Pi, поэтому `bash` агента его не печатает.
//! Серверы владельца копируются разбором, ссылку на его `mcp.json` класть нельзя:
//! в изолированном исполнении файл должен содержать только разрешённые серверы.

use crate::adapter::canterlot_mcp::{MODE_FREE_TOOLS, RELAY_SECRET_ENV, SERVER_NAME};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

/// Имя, под которым остаётся сервер владельца, названный как наш.
pub const RENAMED_OWNER: &str = "owner-canterlot";
/// Источник инструментов встроенного MCP-расширения Pi: у всех серверов один.
pub const MCP_SOURCE: &str = "builtin:mcp";

/// Что положить в `mcp.json` этого исполнения.
pub struct McpPlan {
    pub relay: PathBuf,
    pub exec_dir: PathBuf,
    pub secret: String,
    /// Изолированное исполнение: только canterlot и серверы из списка владельца.
    pub isolate: bool,
    /// `[execution].delegate_mcp_servers`.
    pub delegate: Vec<String>,
}

/// Что случилось с конфигурацией владельца: без имён серверов и секретов.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct McpReport {
    /// Файл владельца есть, но не разобрался: остался только canterlot.
    pub invalid_owner: bool,
    /// Серверы владельца, переименованные из-за занятого имени.
    pub renamed: Vec<String>,
    /// Разрешённые серверы, которых нет в конфигурации владельца.
    pub missing: Vec<String>,
}

/// Имена инструментов canterlot, которые в `ask`/`read_only` не спрашивают владельца.
/// Источник у всех MCP-инструментов Pi один, поэтому провенанс несёт `namespace`.
pub fn free_tools() -> Vec<Value> {
    let mut tools: Vec<Value> = ["read", "ls", "grep", "find"]
        .into_iter()
        .map(|name| json!({"name": name, "source": format!("builtin:{name}")}))
        .collect();
    tools.extend(MODE_FREE_TOOLS.into_iter().map(|name| {
        json!({
            "name": format!("mcp__{SERVER_NAME}__{name}"),
            "source": MCP_SOURCE,
            "namespace": format!("mcp__{SERVER_NAME}"),
        })
    }));
    tools
}

fn read_owner(path: &Path) -> (Map<String, Value>, bool) {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (Map::new(), false),
        Err(_) => return (Map::new(), true),
    };
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => return (Map::new(), true),
    };
    let Some(object) = parsed.as_object() else {
        return (Map::new(), true);
    };
    match object.get("mcpServers") {
        None => (Map::new(), false),
        Some(Value::Object(servers)) => (servers.clone(), false),
        Some(_) => (Map::new(), true),
    }
}

/// Собрать серверы: наш всегда первый, дальше владельца по правилам изоляции.
fn servers(owner: &Path, plan: &McpPlan) -> (Map<String, Value>, McpReport) {
    let mut report = McpReport::default();
    let (owner_servers, invalid) = read_owner(&owner.join("mcp.json"));
    report.invalid_owner = invalid;
    let mut out = Map::new();
    out.insert(
        SERVER_NAME.to_owned(),
        json!({
            "command": plan.relay.to_string_lossy(),
            "args": [
                "mcp-relay",
                "--socket",
                plan.exec_dir.join("mcp.sock").to_string_lossy(),
            ],
            "env": {RELAY_SECRET_ENV: plan.secret},
            "exposure": "direct",
        }),
    );
    for (name, config) in owner_servers {
        if plan.isolate && !plan.delegate.contains(&name) {
            continue;
        }
        if name == SERVER_NAME {
            if plan.isolate {
                continue;
            }
            if out.contains_key(RENAMED_OWNER) {
                continue;
            }
            report.renamed.push(name);
            out.insert(RENAMED_OWNER.to_owned(), config);
            continue;
        }
        out.insert(name, config);
    }
    if plan.isolate {
        report.missing = plan
            .delegate
            .iter()
            .filter(|name| !out.contains_key(*name))
            .cloned()
            .collect();
    }
    (out, report)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_file_name(format!(".mcp.json.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&temporary, path)
}

/// Записать `mcp.json` каталога агента. Файл создаётся 0600 сразу: между
/// созданием и записью секрет не лежит в файле с чужими правами.
pub fn write(owner: &Path, agent_dir: &Path, plan: &McpPlan) -> io::Result<McpReport> {
    let (servers, report) = servers(owner, plan);
    let text = serde_json::to_vec(&json!({"mcpServers": servers})).map_err(io::Error::other)?;
    write_private(&agent_dir.join("mcp.json"), &text)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::PermissionsExt as _,
        path::{Path, PathBuf},
    };
    use tempfile::TempDir;

    fn plan(exec: &Path, isolate: bool, delegate: &[&str]) -> McpPlan {
        McpPlan {
            relay: PathBuf::from("/srv/worker"),
            exec_dir: exec.to_path_buf(),
            secret: "test-relay-secret".into(),
            isolate,
            delegate: delegate.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn owner(root: &Path, servers: Value) -> PathBuf {
        let owner = root.join("owner");
        fs::create_dir_all(&owner).unwrap();
        fs::write(
            owner.join("mcp.json"),
            json!({"mcpServers": servers}).to_string(),
        )
        .unwrap();
        owner
    }

    fn written(root: &Path, owner: &Path, plan: &McpPlan) -> (Value, McpReport) {
        let agent = root.join("agent");
        fs::create_dir_all(&agent).unwrap();
        let report = write(owner, &agent, plan).unwrap();
        let text = fs::read(agent.join("mcp.json")).unwrap();
        (serde_json::from_slice(&text).unwrap(), report)
    }

    fn names(config: &Value) -> Vec<&str> {
        config["mcpServers"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn owner_session_keeps_owner_servers_and_renames_ours() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "canterlot": {"command": "owner-canterlot"},
                "context7": {"url": "https://example.invalid/mcp"},
                "nanokvm": {"command": "/bin/true"},
            }),
        );
        let exec = root.path().join("exec");
        let (config, report) = written(root.path(), &owner, &plan(&exec, false, &[]));
        assert_eq!(
            names(&config),
            ["canterlot", "context7", "nanokvm", "owner-canterlot"]
        );
        assert_eq!(report.renamed, ["canterlot"]);
        assert!(!report.invalid_owner);
        let ours = &config["mcpServers"]["canterlot"];
        assert_eq!(ours["command"], "/srv/worker");
        assert_eq!(
            ours["args"],
            json!([
                "mcp-relay",
                "--socket",
                exec.join("mcp.sock").to_string_lossy()
            ])
        );
        assert_eq!(ours["env"][RELAY_SECRET_ENV], "test-relay-secret");
        assert_eq!(ours["exposure"], "direct");
        assert_eq!(
            config["mcpServers"]["owner-canterlot"]["command"],
            "owner-canterlot"
        );
    }

    #[test]
    fn isolated_session_keeps_only_the_allow_list() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "canterlot": {"command": "owner-canterlot"},
                "context7": {"url": "https://example.invalid/mcp"},
                "nanokvm": {"command": "/bin/true"},
            }),
        );
        let exec = root.path().join("exec");
        let (config, report) = written(root.path(), &owner, &plan(&exec, true, &["context7"]));
        assert_eq!(names(&config), ["canterlot", "context7"]);
        assert!(report.renamed.is_empty());
        assert!(report.missing.is_empty());
    }

    #[test]
    fn an_allowed_server_missing_from_the_owner_file_is_reported_by_name() {
        let root = TempDir::new().unwrap();
        let owner = owner(root.path(), json!({"context7": {"url": "u"}}));
        let exec = root.path().join("exec");
        let (config, report) = written(
            root.path(),
            &owner,
            &plan(&exec, true, &["context7", "ask"]),
        );
        assert_eq!(names(&config), ["canterlot", "context7"]);
        assert_eq!(report.missing, ["ask"]);
    }

    #[test]
    fn missing_or_invalid_owner_file_leaves_only_canterlot() {
        let root = TempDir::new().unwrap();
        let exec = root.path().join("exec");
        let absent = root.path().join("absent");
        let (config, report) = written(root.path(), &absent, &plan(&exec, false, &[]));
        assert_eq!(names(&config), ["canterlot"]);
        assert!(!report.invalid_owner);

        let broken = root.path().join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("mcp.json"), "{not json").unwrap();
        let (config, report) = written(root.path(), &broken, &plan(&exec, false, &[]));
        assert_eq!(names(&config), ["canterlot"]);
        assert!(report.invalid_owner);
    }

    #[test]
    fn the_file_is_private_from_creation() {
        let root = TempDir::new().unwrap();
        let owner = owner(root.path(), json!({}));
        let agent = root.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        let exec = root.path().join("exec");
        write(&owner, &agent, &plan(&exec, false, &[])).unwrap();
        let mode = fs::metadata(agent.join("mcp.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!agent.join("mcp.json").is_symlink());
    }

    #[test]
    fn free_tools_name_their_server_so_a_same_named_tool_elsewhere_is_not_free() {
        let tools = free_tools();
        let mcp: Vec<&Value> = tools
            .iter()
            .filter(|tool| tool["namespace"].is_string())
            .collect();
        assert!(!mcp.is_empty());
        for tool in mcp {
            assert_eq!(tool["source"], MCP_SOURCE);
            assert_eq!(tool["namespace"], format!("mcp__{SERVER_NAME}"));
            let name = tool["name"].as_str().unwrap();
            assert!(name.starts_with(&format!("mcp__{SERVER_NAME}__")), "{name}");
        }
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == format!("mcp__{SERVER_NAME}__memory_write"))
        );
    }
}
