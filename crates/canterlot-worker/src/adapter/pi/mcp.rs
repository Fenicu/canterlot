//! Сгенерированный `mcp.json` каталога агента Pi.
//!
//! Свой сервер `canterlot` ведёт в relay исполнения; секрет сокета лежит здесь
//! литералом, а не в окружении Pi, поэтому `env` и командная строка его не выдают.
//! Ограничение то же, что у OpenCode: процесс того же uid, которому доступен
//! каталог агента (в `bypass` это `bash` сессии), может прочитать файл. Допуск
//! брокера на секрете не держится: он проверяет uid, родство процессов и секрет.
//! Серверы владельца копируются разбором, ссылку на его `mcp.json` класть нельзя:
//! в изолированном исполнении файл должен содержать только разрешённые серверы.

use crate::adapter::canterlot_mcp::{MODE_FREE_TOOLS, RELAY_SECRET_ENV, SERVER_NAME};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

/// Имя, под которым остаётся сервер владельца, названный как наш.
pub const RENAMED_OWNER: &str = "owner-canterlot";
/// Источник инструментов встроенного MCP-расширения Pi: у всех серверов один.
pub const MCP_SOURCE: &str = "builtin:mcp";
/// Отдельный канал наблюдения за namespace MCP; готовность relay идёт другим.
pub const TOOLS_STATUS_KEY: &str = "canterlot-mcp-tools";
/// Слово состояния: инструменты этого namespace были видны Pi при наблюдении.
/// Это не доказательство живого соединения, входа или ошибки.
pub const TOOLS_VISIBLE: &str = "tools_visible";
const TOOLS_PREFIX: &str = "tools-visible:";
/// Потолки показа те же, что у сопровождения и хаба.
pub const MAX_KNOWN_SERVERS: usize = 64;
pub const MAX_KNOWN_NAME_CHARS: usize = 128;
/// Потолки observational-канала: проверяются до разбора JSON и до отправки.
pub const MAX_TOOLS_STATUS_BYTES: usize = 64 * 1024;
pub const MAX_TOOLS_NAMESPACES: usize = 256;
pub const MAX_TOOLS_NAMESPACE_CHARS: usize = 256;
pub const MAX_TOOLS_RUNTIME_CHARS: usize = 128;

/// Наблюдение расширения: экземпляр рантайма и namespace из `pi.getAllTools()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolsNotice {
    pub runtime: String,
    pub namespaces: Vec<String>,
}

/// Сервер этого исполнения и его точный namespace. Имя берётся из отчёта
/// `mcp.json`, а не из кадра расширения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownServer {
    pub name: String,
    pub namespace: String,
}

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
    /// Переименования: (как было, под каким именем осталось).
    pub renamed: Vec<(String, String)>,
    /// Разрешённые серверы, которых нет в конфигурации владельца.
    pub missing: Vec<String>,
    /// Имена серверов в записанном файле: по ним строятся разрешённые namespace.
    pub servers: Vec<String>,
}

/// Namespace сервера MCP у Pi: `mcp__<имя>` с `-`, заменёнными на `_`.
pub fn namespace(server: &str) -> String {
    format!("mcp__{}", server.replace('-', "_"))
}

/// Разбор наблюдения за namespace: `tools-visible:<runtime>:<nonce>:<json>`.
/// Всё, что не совпало по каналу, nonce или форме, отбрасывается целиком: сырой
/// текст статуса не попадает ни в события, ни в диагностику.
pub fn parse_tools_status(frame: &Value, nonce: &str) -> Option<ToolsNotice> {
    if frame.get("type").and_then(Value::as_str) != Some("extension_ui_request")
        || frame.get("method").and_then(Value::as_str) != Some("setStatus")
        || frame.get("statusKey").and_then(Value::as_str) != Some(TOOLS_STATUS_KEY)
    {
        return None;
    }
    let text = frame.get("statusText").and_then(Value::as_str)?;
    if text.len() > MAX_TOOLS_STATUS_BYTES {
        return None;
    }
    let rest = text.strip_prefix(TOOLS_PREFIX)?;
    let (runtime, rest) = rest.split_once(':')?;
    if runtime.is_empty()
        || runtime.chars().count() > MAX_TOOLS_RUNTIME_CHARS
        || runtime.chars().any(char::is_control)
    {
        return None;
    }
    let rest = rest.strip_prefix(nonce)?.strip_prefix(':')?;
    let namespaces: Vec<String> = serde_json::from_str(rest).ok()?;
    if namespaces.len() > MAX_TOOLS_NAMESPACES
        || !namespaces.iter().all(|namespace| {
            namespace.starts_with("mcp__")
                && namespace.chars().count() <= MAX_TOOLS_NAMESPACE_CHARS
                && !namespace.chars().any(char::is_control)
        })
    {
        return None;
    }
    Some(ToolsNotice {
        runtime: runtime.to_owned(),
        namespaces,
    })
}

/// Имя сервера для показа: только допустимое имя конфигурации MCP, как у
/// OpenCode. Зарезервированное имя canterlot — наш собственный сервер; владелец
/// с таким именем уже переименован в отчёте.
fn visible_name(name: &str) -> bool {
    name == SERVER_NAME
        || (name.len() <= MAX_KNOWN_NAME_CHARS && crate::machine::mcp_config::valid_name(name))
}

/// Имена серверов, которым можно верить при показе: только из отчёта этого
/// исполнения, с однозначным обратным отображением namespace → имя. Два имени,
/// слипшиеся после замены `-` на `_`, не показываются ни одним из них; URL и
/// пути ключом сервера не считаются. Потолок строк применяется к фактически
/// видимым серверам при наблюдении, а не к списку конфигурации.
pub fn known_servers(servers: &[String]) -> Vec<KnownServer> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in servers {
        *counts.entry(namespace(name)).or_default() += 1;
    }
    let mut known: Vec<KnownServer> = servers
        .iter()
        .filter(|name| visible_name(name))
        .filter_map(|name| {
            let namespace = namespace(name);
            (counts.get(&namespace) == Some(&1)).then(|| KnownServer {
                name: name.clone(),
                namespace,
            })
        })
        .collect();
    known.sort_by(|left, right| left.name.cmp(&right.name));
    known
}

/// Встроенные инструменты чтения: свободны в любом режиме, и без MCP.
pub fn builtin_free_tools() -> Vec<Value> {
    ["read", "ls", "grep", "find"]
        .into_iter()
        .map(|name| json!({"name": name, "source": format!("builtin:{name}")}))
        .collect()
}

/// Свободные инструменты canterlot. Свободны в любом исполнении: замена сервера
/// `canterlot` проектным конфигом не даёт relay подключиться, и старт падает.
pub fn free_tools() -> Vec<Value> {
    let mut tools = builtin_free_tools();
    tools.extend(MODE_FREE_TOOLS.into_iter().map(|name| {
        json!({
            "name": format!("mcp__{SERVER_NAME}__{name}"),
            "source": MCP_SOURCE,
            "namespace": namespace(SERVER_NAME),
        })
    }));
    tools
}

struct OwnerConfig {
    servers: Map<String, Value>,
    auto_enable_codemode: Option<bool>,
}

fn read_owner(path: &Path) -> (OwnerConfig, bool) {
    let empty = || OwnerConfig {
        servers: Map::new(),
        auto_enable_codemode: None,
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (empty(), false),
        Err(_) => return (empty(), true),
    };
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        Err(_) => return (empty(), true),
    };
    let Some(object) = parsed.as_object() else {
        return (empty(), true);
    };
    let servers = match object.get("mcpServers") {
        None => Map::new(),
        Some(Value::Object(servers)) => servers.clone(),
        Some(_) => return (empty(), true),
    };
    let auto_enable_codemode = object.get("autoEnableCodemode").and_then(Value::as_bool);
    (
        OwnerConfig {
            servers,
            auto_enable_codemode,
        },
        false,
    )
}

fn unused_name(out: &Map<String, Value>, taken: &HashSet<String>, base: &str) -> String {
    if !out.contains_key(base) && !taken.contains(base) {
        return base.to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base}-{index}");
        if !out.contains_key(&candidate) && !taken.contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// Сервер владельца для делегата. Pi по умолчанию прячет инструменты MCP в
/// codemode, где слабая модель их не находит; если владелец не выбрал выдачу
/// сам, объявляем инструменты модели сразу.
fn delegate_server(mut config: Value) -> Value {
    if let Some(object) = config.as_object_mut()
        && !object.contains_key("exposure")
        && !object.contains_key("toolExposure")
    {
        object.insert("exposure".to_owned(), Value::String("direct".to_owned()));
    }
    config
}

fn canterlot_server(plan: &McpPlan) -> Value {
    json!({
        "command": plan.relay.to_string_lossy(),
        "args": [
            "mcp-relay",
            "--socket",
            plan.exec_dir.join("mcp.sock").to_string_lossy(),
        ],
        "env": {RELAY_SECRET_ENV: plan.secret},
        "exposure": "direct",
    })
}

/// Собрать серверы: наш всегда первый, дальше владельца по правилам изоляции.
fn servers(owner: &Path, plan: &McpPlan) -> (Map<String, Value>, Option<bool>, McpReport) {
    let mut report = McpReport::default();
    let (owner, invalid) = read_owner(&owner.join("mcp.json"));
    report.invalid_owner = invalid;
    let mut out = Map::new();
    out.insert(SERVER_NAME.to_owned(), canterlot_server(plan));
    let taken: HashSet<String> = owner.servers.keys().cloned().collect();
    for (name, config) in owner.servers {
        if plan.isolate && !plan.delegate.contains(&name) {
            continue;
        }
        if name == SERVER_NAME {
            if plan.isolate {
                continue;
            }
            let renamed = unused_name(&out, &taken, RENAMED_OWNER);
            report.renamed.push((name, renamed.clone()));
            out.insert(renamed, config);
            continue;
        }
        out.insert(
            name,
            if plan.isolate {
                delegate_server(config)
            } else {
                config
            },
        );
    }
    if plan.isolate {
        report.missing = plan
            .delegate
            .iter()
            .filter(|name| !out.contains_key(*name))
            .cloned()
            .collect();
    }
    report.servers = out.keys().cloned().collect();
    (out, owner.auto_enable_codemode, report)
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
    let (servers, auto_enable_codemode, report) = servers(owner, plan);
    let mut config = Map::new();
    config.insert("mcpServers".to_owned(), Value::Object(servers));
    if let Some(enabled) = auto_enable_codemode {
        config.insert("autoEnableCodemode".to_owned(), Value::Bool(enabled));
    }
    let text = serde_json::to_vec(&Value::Object(config)).map_err(io::Error::other)?;
    write_private(&agent_dir.join("mcp.json"), &text)?;
    Ok(report)
}

/// Записать `mcp.json` только с сервером canterlot, не читая конфигурацию
/// владельца: нативное исполнение не наследует чужой конфиг MCP.
pub fn write_canterlot_only(agent_dir: &Path, plan: &McpPlan) -> io::Result<McpReport> {
    let mut servers = Map::new();
    servers.insert(SERVER_NAME.to_owned(), canterlot_server(plan));
    let mut config = Map::new();
    config.insert("mcpServers".to_owned(), Value::Object(servers));
    let text = serde_json::to_vec(&Value::Object(config)).map_err(io::Error::other)?;
    write_private(&agent_dir.join("mcp.json"), &text)?;
    Ok(McpReport {
        servers: vec![SERVER_NAME.to_owned()],
        ..Default::default()
    })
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
        assert_eq!(
            report.renamed,
            [("canterlot".to_owned(), "owner-canterlot".to_owned())]
        );
        assert_eq!(
            report.servers,
            ["canterlot", "context7", "nanokvm", "owner-canterlot"]
        );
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
    fn a_taken_owner_canterlot_name_gets_the_next_free_one() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "canterlot": {"command": "owner-canterlot"},
                "owner-canterlot": {"command": "kept"},
                "owner-canterlot-2": {"command": "kept-too"},
            }),
        );
        let exec = root.path().join("exec");
        let (config, report) = written(root.path(), &owner, &plan(&exec, false, &[]));
        assert_eq!(
            names(&config),
            [
                "canterlot",
                "owner-canterlot",
                "owner-canterlot-2",
                "owner-canterlot-3"
            ]
        );
        assert_eq!(
            report.renamed,
            [("canterlot".to_owned(), "owner-canterlot-3".to_owned())]
        );
        assert_eq!(
            config["mcpServers"]["owner-canterlot-3"]["command"],
            "owner-canterlot"
        );
        assert_eq!(config["mcpServers"]["owner-canterlot"]["command"], "kept");
    }

    #[test]
    fn validated_top_level_options_are_preserved() {
        let root = TempDir::new().unwrap();
        let owner = root.path().join("owner");
        fs::create_dir_all(&owner).unwrap();
        fs::write(
            owner.join("mcp.json"),
            json!({"mcpServers": {}, "autoEnableCodemode": false}).to_string(),
        )
        .unwrap();
        let exec = root.path().join("exec");
        let (config, _) = written(root.path(), &owner, &plan(&exec, false, &[]));
        assert_eq!(config["autoEnableCodemode"], false);

        fs::write(
            owner.join("mcp.json"),
            json!({"mcpServers": {}, "autoEnableCodemode": "yes"}).to_string(),
        )
        .unwrap();
        let (config, _) = written(root.path(), &owner, &plan(&exec, false, &[]));
        assert!(config.get("autoEnableCodemode").is_none());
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
    fn an_allowed_server_without_exposure_is_direct_for_a_delegate() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "context7": {
                    "url": "https://example.invalid/mcp",
                    "headers": {"Authorization": "Bearer example"},
                },
            }),
        );
        let exec = root.path().join("exec");
        let (config, _) = written(root.path(), &owner, &plan(&exec, true, &["context7"]));
        let server = &config["mcpServers"]["context7"];
        assert_eq!(server["exposure"], "direct");
        assert_eq!(server["url"], "https://example.invalid/mcp");
        assert_eq!(server["headers"]["Authorization"], "Bearer example");
    }

    #[test]
    fn an_allowed_server_with_exposure_keeps_the_owner_choice() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({"context7": {"url": "u", "exposure": "codemode"}}),
        );
        let exec = root.path().join("exec");
        let (config, _) = written(root.path(), &owner, &plan(&exec, true, &["context7"]));
        assert_eq!(config["mcpServers"]["context7"]["exposure"], "codemode");
    }

    #[test]
    fn an_allowed_server_with_only_tool_exposure_is_copied_unchanged() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({"context7": {
                "command": "python3",
                "args": ["-m", "server"],
                "toolExposure": {"ping": "direct"},
            }}),
        );
        let exec = root.path().join("exec");
        let (config, _) = written(root.path(), &owner, &plan(&exec, true, &["context7"]));
        let server = &config["mcpServers"]["context7"];
        assert!(server.get("exposure").is_none());
        assert_eq!(server["toolExposure"], json!({"ping": "direct"}));
        assert_eq!(server["command"], "python3");
        assert_eq!(server["args"], json!(["-m", "server"]));
    }

    #[test]
    fn an_owner_session_does_not_add_exposure_to_owner_servers() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({"context7": {"url": "https://example.invalid/mcp"}}),
        );
        let exec = root.path().join("exec");
        let (config, _) = written(root.path(), &owner, &plan(&exec, false, &[]));
        assert!(config["mcpServers"]["context7"].get("exposure").is_none());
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

    #[test]
    fn known_servers_keep_only_valid_unambiguous_names() {
        let servers = vec![
            "canterlot".to_owned(),
            "context7".to_owned(),
            "a-b".to_owned(),
            "a_b".to_owned(),
            "owner-canterlot".to_owned(),
            "https://example.invalid/mcp".to_owned(),
            "../path".to_owned(),
            "bad name".to_owned(),
            "-leading".to_owned(),
            "x".repeat(129),
        ];
        let known = known_servers(&servers);
        assert_eq!(
            known,
            vec![
                KnownServer {
                    name: "canterlot".into(),
                    namespace: "mcp__canterlot".into(),
                },
                KnownServer {
                    name: "context7".into(),
                    namespace: "mcp__context7".into(),
                },
                KnownServer {
                    name: "owner-canterlot".into(),
                    namespace: "mcp__owner_canterlot".into(),
                },
            ]
        );
    }

    #[test]
    fn known_servers_keep_every_valid_configured_name_for_the_observed_cap() {
        let many: Vec<String> = (0..70).map(|index| format!("srv-{index:02}")).collect();
        let known = known_servers(&many);
        assert_eq!(known.len(), 70);
        assert_eq!(known[0].name, "srv-00");
        assert_eq!(known[69].name, "srv-69");
    }

    #[test]
    fn known_servers_carry_no_config_values() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "remote": {
                    "url": "https://user:password@example.invalid/mcp",
                    "headers": {"Authorization": "Bearer SECRET"},
                },
                "local": {
                    "command": "/bin/secret",
                    "args": ["--token", "SECRET"],
                    "env": {"API_KEY": "SECRET"},
                },
            }),
        );
        let exec = root.path().join("exec");
        let (_, report) = written(root.path(), &owner, &plan(&exec, false, &[]));
        let known = known_servers(&report.servers);
        let text = known
            .iter()
            .flat_map(|server| [server.name.as_str(), server.namespace.as_str()])
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            "https://",
            "password",
            "Authorization",
            "Bearer",
            "/bin/",
            "--token",
            "API_KEY",
            "SECRET",
        ] {
            assert!(!text.contains(needle), "{needle} leaked into {text}");
        }
    }

    #[test]
    fn owner_and_isolated_reports_expose_only_their_own_servers() {
        let root = TempDir::new().unwrap();
        let owner = owner(
            root.path(),
            json!({
                "canterlot": {"command": "owner-canterlot"},
                "context7": {"command": "/bin/true"},
                "nanokvm": {"command": "/bin/true"},
            }),
        );
        let exec = root.path().join("exec");
        let (_, owner_report) = written(root.path(), &owner, &plan(&exec, false, &[]));
        let owner_names: Vec<String> = known_servers(&owner_report.servers)
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(
            owner_names,
            ["canterlot", "context7", "nanokvm", "owner-canterlot"]
        );

        let (_, isolated) = written(root.path(), &owner, &plan(&exec, true, &[]));
        let isolated_names: Vec<String> = known_servers(&isolated.servers)
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(isolated_names, ["canterlot"]);

        let (_, delegated) = written(root.path(), &owner, &plan(&exec, true, &["context7"]));
        let delegated_names: Vec<String> = known_servers(&delegated.servers)
            .into_iter()
            .map(|server| server.name)
            .collect();
        assert_eq!(delegated_names, ["canterlot", "context7"]);
    }

    fn tools_frame(text: &str) -> Value {
        json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": TOOLS_STATUS_KEY,
            "statusText": text,
        })
    }

    #[test]
    fn a_tools_status_needs_our_key_nonce_runtime_and_a_namespace_list() {
        assert_eq!(
            parse_tools_status(
                &tools_frame(
                    r#"tools-visible:runtime-1:nonce-1:["mcp__canterlot","mcp__context7"]"#
                ),
                "nonce-1"
            ),
            Some(ToolsNotice {
                runtime: "runtime-1".into(),
                namespaces: vec!["mcp__canterlot".into(), "mcp__context7".into()],
            })
        );
        let invalid = [
            tools_frame(r#"tools-visible:runtime-1:other:["mcp__canterlot"]"#),
            tools_frame(r#"tools-visible::nonce-1:["mcp__canterlot"]"#),
            tools_frame(r#"tools-visible:runtime-1:nonce-1:not-json"#),
            tools_frame(r#"tools-visible:runtime-1:nonce-1:["not-mcp"]"#),
            tools_frame(r#"tools-visible:runtime-1:nonce-1:[1]"#),
            tools_frame("tools-visible:runtime-1:nonce-1:{\"runtime\":\"raw\"}"),
            json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": "canterlot-mcp",
                "statusText": r#"tools-visible:runtime-1:nonce-1:["mcp__canterlot"]"#,
            }),
            json!({
                "type": "extension_ui_request",
                "method": "notify",
                "statusKey": TOOLS_STATUS_KEY,
                "statusText": r#"tools-visible:runtime-1:nonce-1:["mcp__canterlot"]"#,
            }),
        ];
        for frame in invalid {
            assert_eq!(parse_tools_status(&frame, "nonce-1"), None, "{frame}");
        }
    }

    #[test]
    fn an_oversized_or_unbounded_tools_status_is_rejected() {
        let oversized = format!(
            r#"tools-visible:runtime-1:nonce-1:["{}"]"#,
            "x".repeat(MAX_TOOLS_STATUS_BYTES)
        );
        let long_runtime = format!(
            r#"tools-visible:{}:nonce-1:["mcp__canterlot"]"#,
            "r".repeat(MAX_TOOLS_RUNTIME_CHARS + 1)
        );
        let long_namespace = format!(
            r#"tools-visible:runtime-1:nonce-1:["mcp__{}"]"#,
            "x".repeat(MAX_TOOLS_NAMESPACE_CHARS)
        );
        let too_many = format!(
            r#"tools-visible:runtime-1:nonce-1:[{}]"#,
            (0..MAX_TOOLS_NAMESPACES + 1)
                .map(|_| r#""mcp__canterlot""#)
                .collect::<Vec<_>>()
                .join(",")
        );
        for text in [oversized, long_runtime, long_namespace, too_many] {
            assert_eq!(
                parse_tools_status(&tools_frame(&text), "nonce-1"),
                None,
                "{}",
                text.len()
            );
        }
    }
}
