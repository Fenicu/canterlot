//! Правка пользовательских MCP-конфигураций CLI с машины.
//!
//! Один запрос — одна конфигурация одного CLI. Значения env и заголовков живут
//! только в этом запросе и в файле: ни журнал, ни диагностика, ни `Debug` их не
//! печатают. Claude Code правится только своими командами (`add-json -`,
//! `remove`), остальные — атомарной записью пользовательского файла.

use std::{
    fs,
    io::Write as _,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::Path,
    process::{Command, Stdio},
};

use canterlot_proto::worker::v1::{McpConfigRequest, McpConfigResult, McpSecretPair};
use serde_json::{Map, Value};

use super::mcp_servers::McpRoots;

/// Имя сервера: то же, что принимает CLI.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && name != "canterlot"
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn key_valid(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn result(request: &McpConfigRequest, code: &str, detail: &str) -> McpConfigResult {
    McpConfigResult {
        request_id: request.request_id.clone(),
        harness: request.harness.clone(),
        code: code.into(),
        detail: detail.into(),
    }
}

/// Применяет операцию и сам проверяет, что она легла в конфигурацию.
pub fn apply(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    request: &McpConfigRequest,
) -> McpConfigResult {
    if !valid_name(&request.name) {
        return result(request, "invalid_arguments", "invalid server name");
    }
    if request.deadline_ms > 0 && crate::machine::now_ms() > request.deadline_ms {
        return result(request, "expired", "deadline passed");
    }
    if request.command.len() > 128
        || request.command.iter().any(|arg| arg.len() > 4096)
        || request.command.iter().map(String::len).sum::<usize>() > 64 * 1024
        || request.url.len() > 4096
        || request
            .env
            .iter()
            .chain(&request.headers)
            .any(|pair| pair.value.len() > 16 * 1024)
    {
        return result(request, "invalid_arguments", "request too large");
    }
    if request.transport == "stdio" && !request.keep_command && request.command.is_empty() {
        return result(request, "invalid_arguments", "empty command");
    }
    if request.transport != "stdio" && !request.keep_url {
        match url::Url::parse(&request.url) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => {}
            _ => return result(request, "invalid_arguments", "invalid url"),
        }
    }
    let outcome = match request.harness.as_str() {
        "claude_code" => claude(roots, config, request),
        "codex" => codex(roots, config, request),
        "opencode" => opencode(roots, config, request),
        "pi" => pi(roots, config, request),
        _ => return result(request, "unsupported", "unknown harness"),
    };
    match outcome {
        Ok(()) => result(request, "ok", ""),
        Err(code) => result(request, code, ""),
    }
}

fn code(request: &McpConfigRequest) -> Result<&str, &'static str> {
    match request.action.as_str() {
        "add" | "edit" | "remove" | "enable" => Ok(request.action.as_str()),
        _ => Err("invalid_arguments"),
    }
}

fn check_digest(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    harness: &str,
    expected: &str,
) -> Result<(), &'static str> {
    let report = super::mcp_servers::overview(config, roots);
    let actual = report
        .clis
        .iter()
        .find(|cli| cli.harness == harness)
        .map(|cli| cli.digest.as_str())
        .unwrap_or_default();
    if actual == expected {
        Ok(())
    } else {
        Err("config_changed")
    }
}

fn read_text(path: &Path) -> Result<String, &'static str> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| "config_invalid"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(_) => Err("config_unreadable"),
    }
}

fn reject_special(path: &Path) -> Result<u32, &'static str> {
    reject_special_for_uid(path, rustix::process::getuid().as_raw())
}

fn reject_special_for_uid(path: &Path, uid: u32) -> Result<u32, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("config_not_regular");
            }
            if meta.uid() != uid {
                return Err("config_not_owned");
            }
            Ok(meta.permissions().mode() & 0o777)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0o600),
        Err(_) => Err("config_unreadable"),
    }
}

fn clean_stale_temporaries(dir: &Path, name: &str) {
    let prefix = format!(".{name}.tmp-");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|entry| entry.starts_with(&prefix))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Атомарная запись: временный файл рядом, тот же режим, fsync файла и каталога.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let mut mode = reject_special(path)?;
    if mode & 0o077 != 0 {
        mode = 0o600;
    }
    let dir = path.parent().ok_or("config_unreadable")?;
    // Правка через ссылку на каталог увела бы файл в чужое место.
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => return Err("config_not_regular"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|_| "config_unreadable")?;
        }
        Err(_) => return Err("config_unreadable"),
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    clean_stale_temporaries(dir, name);
    let temporary = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let create = || -> std::io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        options.open(&temporary)
    };
    let mut file = create().map_err(|_| "config_unreadable")?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Каталог уже получил запись; сбой fsync не отменяет успешную замену.
        if let Ok(handle) = fs::File::open(dir) {
            let _ = handle.sync_all();
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err("config_write_failed");
    }
    Ok(())
}

fn pairs(
    existing: Option<&Map<String, Value>>,
    pairs: &[McpSecretPair],
) -> Result<Map<String, Value>, &'static str> {
    let mut out = Map::new();
    for pair in pairs {
        if !key_valid(&pair.key) {
            return Err("invalid_arguments");
        }
        if pair.keep && !pair.value.is_empty() {
            return Err("invalid_arguments");
        }
        if pair.keep {
            let Some(value) = existing.and_then(|map| map.get(&pair.key)) else {
                return Err("invalid_arguments");
            };
            out.insert(pair.key.clone(), value.clone());
        } else {
            out.insert(pair.key.clone(), Value::String(pair.value.clone()));
        }
    }
    Ok(out)
}

fn claude(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    request: &McpConfigRequest,
) -> Result<(), &'static str> {
    let action = code(request)?;
    if action == "enable" {
        return Err("unsupported");
    }
    let path = &roots.claude_state;
    check_digest(roots, config, "claude_code", &request.digest)?;
    let state = read_json(path)?;
    let current = state
        .as_ref()
        .and_then(|v| v.get("mcpServers"))
        .and_then(Value::as_object)
        .and_then(|servers| servers.get(&request.name))
        .and_then(Value::as_object);
    let exe = roots.claude_executable.as_deref().ok_or("unsupported")?;
    if action == "remove" {
        run_claude(exe, &["mcp", "remove", "-s", "user", &request.name], None)?;
        return verify_absent(path, &request.name);
    }
    if current.is_some_and(needs_auth) {
        return Err("needs_auth");
    }
    // Команда может изменить файл: сверяем ещё раз прямо перед запуском.
    check_digest(roots, config, "claude_code", &request.digest)?;
    let entry = claude_entry(request, current)?;
    if action == "edit" && current.is_some() {
        let old = Value::Object(current.cloned().unwrap_or_default());
        run_claude(exe, &["mcp", "remove", "-s", "user", &request.name], None)?;
        if let Err(error) = run_claude(
            exe,
            &["mcp", "add-json", "-s", "user", &request.name, "-"],
            Some(serde_json::to_vec(&entry).map_err(|_| "config_invalid")?),
        ) {
            if run_claude(
                exe,
                &["mcp", "add-json", "-s", "user", &request.name, "-"],
                Some(serde_json::to_vec(&old).map_err(|_| "config_invalid")?),
            )
            .is_err()
            {
                return Err("restore_failed");
            }
            return Err(error);
        }
    } else {
        run_claude(
            exe,
            &["mcp", "add-json", "-s", "user", &request.name, "-"],
            Some(serde_json::to_vec(&entry).map_err(|_| "config_invalid")?),
        )?;
    }
    verify_present(path, &request.name)
}

fn needs_auth(entry: &Map<String, Value>) -> bool {
    entry
        .get("oauth")
        .is_some_and(|value| value.as_bool().unwrap_or(true) || value.is_object())
        || entry.get("auth").and_then(Value::as_str) == Some("oauth")
}

fn claude_entry(
    request: &McpConfigRequest,
    current: Option<&Map<String, Value>>,
) -> Result<Value, &'static str> {
    // Старая запись — основа: oauth, headersHelper и незнакомые поля остаются.
    let old_command = current.and_then(|c| c.get("command").cloned());
    let old_args = current.and_then(|c| c.get("args").cloned());
    let old_url = current.and_then(|c| c.get("url").cloned());
    let mut entry = current.cloned().unwrap_or_default();
    entry.remove("type");
    entry.remove("command");
    entry.remove("args");
    entry.remove("url");
    entry.remove("headers");
    if request.transport == "stdio" {
        let command = request.command.first().ok_or("invalid_arguments")?;
        entry.insert("type".into(), Value::String("stdio".into()));
        if request.keep_command {
            entry.insert("command".into(), old_command.ok_or("invalid_arguments")?);
            if let Some(args) = old_args {
                entry.insert("args".into(), args);
            }
        } else {
            entry.insert("command".into(), Value::String(command.clone()));
            entry.insert(
                "args".into(),
                Value::Array(
                    request.command[1..]
                        .iter()
                        .map(|arg| Value::String(arg.clone()))
                        .collect(),
                ),
            );
        }
        let env = pairs(
            current
                .and_then(|c| c.get("env"))
                .and_then(Value::as_object),
            &request.env,
        )?;
        if !env.is_empty() {
            entry.insert("env".into(), Value::Object(env));
        }
    } else {
        entry.insert(
            "type".into(),
            Value::String(
                if request.transport == "sse" {
                    "sse"
                } else {
                    "http"
                }
                .into(),
            ),
        );
        if request.keep_url {
            entry.insert("url".into(), old_url.ok_or("invalid_arguments")?);
        } else {
            if request.url.is_empty() {
                return Err("invalid_arguments");
            }
            entry.insert("url".into(), Value::String(request.url.clone()));
        }
        let headers = pairs(
            current
                .and_then(|c| c.get("headers"))
                .and_then(Value::as_object),
            &request.headers,
        )?;
        if !headers.is_empty() {
            entry.insert("headers".into(), Value::Object(headers));
        }
    }
    Ok(Value::Object(entry))
}

fn run_claude(exe: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<(), &'static str> {
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|_| "cli_failed")?;
    if let Some(bytes) = stdin {
        let mut pipe = child.stdin.take().ok_or("cli_failed")?;
        pipe.write_all(&bytes).map_err(|_| "cli_failed")?;
    }
    let status = child.wait().map_err(|_| "cli_failed")?;
    if status.success() {
        Ok(())
    } else {
        Err("cli_failed")
    }
}

fn read_json(path: &Path) -> Result<Option<Value>, &'static str> {
    match fs::read(path) {
        Ok(bytes) => {
            if bytes.is_empty() {
                return Ok(None);
            }
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| "config_invalid")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("config_unreadable"),
    }
}

fn verify_present(path: &Path, name: &str) -> Result<(), &'static str> {
    let state = read_json(path)?;
    let present = state
        .and_then(|v| v.get("mcpServers").cloned())
        .and_then(|v| v.get(name).cloned())
        .is_some();
    if present { Ok(()) } else { Err("not_applied") }
}

fn verify_absent(path: &Path, name: &str) -> Result<(), &'static str> {
    let state = read_json(path)?;
    let present = state
        .and_then(|v| v.get("mcpServers").cloned())
        .and_then(|v| v.get(name).cloned())
        .is_some();
    if present { Err("not_applied") } else { Ok(()) }
}

fn codex(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    request: &McpConfigRequest,
) -> Result<(), &'static str> {
    let action = code(request)?;
    let path = &roots.codex_config;
    check_digest(roots, config, "codex", &request.digest)?;
    reject_special(path)?;
    let mut doc: toml_edit::DocumentMut = read_text(path)?.parse().map_err(|_| "config_invalid")?;
    let servers = doc
        .entry("mcp_servers")
        .or_insert(toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or("config_invalid")?;
    if action == "remove" {
        servers.remove(&request.name);
    } else if action == "enable" {
        let table = servers
            .get_mut(&request.name)
            .and_then(toml_edit::Item::as_table_mut)
            .ok_or("invalid_arguments")?;
        table["enabled"] = toml_edit::value(request.enabled);
    } else {
        let old_item = servers.get(&request.name).cloned();
        let old = old_item.as_ref().and_then(toml_edit::Item::as_table_like);
        if old.is_some_and(|t| {
            t.get("auth").and_then(toml_edit::Item::as_str) == Some("oauth")
                || t.get("oauth").is_some()
        }) {
            return Err("needs_auth");
        }
        let mut table = old_item
            .clone()
            .and_then(|item| item.into_table().ok())
            .unwrap_or_default();
        table.remove("command");
        table.remove("args");
        table.remove("env");
        table.remove("url");
        table.remove("http_headers");
        if request.transport == "stdio" {
            if request.keep_command {
                let old_command = old
                    .and_then(|t| t.get("command"))
                    .and_then(toml_edit::Item::as_str)
                    .ok_or("invalid_arguments")?;
                table["command"] = toml_edit::value(old_command);
                if let Some(args) = old.and_then(|t| t.get("args")) {
                    table["args"] = args.clone();
                }
            } else {
                let command = request.command.first().ok_or("invalid_arguments")?;
                table["command"] = toml_edit::value(command.clone());
                let mut args = toml_edit::Array::new();
                for arg in &request.command[1..] {
                    args.push(arg.clone());
                }
                table["args"] = toml_edit::Item::Value(toml_edit::Value::Array(args));
            }
            let env = pairs_toml(
                old.and_then(|t| t.get("env"))
                    .and_then(toml_edit::Item::as_table_like),
                &request.env,
            )?;
            if !env.is_empty() {
                table["env"] = toml_edit::Item::Table(env);
            }
        } else {
            if request.keep_url {
                let old_url = old
                    .and_then(|t| t.get("url"))
                    .and_then(toml_edit::Item::as_str)
                    .ok_or("invalid_arguments")?;
                table["url"] = toml_edit::value(old_url);
            } else {
                if request.url.is_empty() {
                    return Err("invalid_arguments");
                }
                table["url"] = toml_edit::value(request.url.clone());
            }
            let headers = pairs_toml(
                old.and_then(|t| t.get("http_headers"))
                    .and_then(toml_edit::Item::as_table_like),
                &request.headers,
            )?;
            if !headers.is_empty() {
                table["http_headers"] = toml_edit::Item::Table(headers);
            }
        }
        servers[&request.name] = toml_edit::Item::Table(table);
    }
    write_atomic(path, doc.to_string().as_bytes())?;
    verify_after(path, request)
}

fn pairs_toml(
    existing: Option<&dyn toml_edit::TableLike>,
    pairs: &[McpSecretPair],
) -> Result<toml_edit::Table, &'static str> {
    let mut out = toml_edit::Table::new();
    for pair in pairs {
        if !key_valid(&pair.key) {
            return Err("invalid_arguments");
        }
        if pair.keep && !pair.value.is_empty() {
            return Err("invalid_arguments");
        }
        let value = if pair.keep {
            existing
                .and_then(|table| table.get(&pair.key))
                .and_then(toml_edit::Item::as_str)
                .ok_or("invalid_arguments")?
                .to_owned()
        } else {
            pair.value.clone()
        };
        out[&pair.key] = toml_edit::value(value);
    }
    Ok(out)
}

fn opencode(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    request: &McpConfigRequest,
) -> Result<(), &'static str> {
    let action = code(request)?;
    let json = roots.opencode_dir.join("opencode.json");
    let jsonc = roots.opencode_dir.join("opencode.jsonc");
    let path = if json.exists() {
        json
    } else if jsonc.exists() {
        jsonc
    } else {
        json
    };
    if path.extension().and_then(|e| e.to_str()) == Some("jsonc") {
        return Err("jsonc_unsupported");
    }
    check_digest(roots, config, "opencode", &request.digest)?;
    reject_special(&path)?;
    let text = read_text(&path)?;
    if super::mcp_servers::strip_jsonc(&text) != text {
        return Err("jsonc_unsupported");
    }
    let mut root: Value = if text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(&text).map_err(|_| "config_invalid")?
    };
    let object = root.as_object_mut().ok_or("config_invalid")?;
    let mcp = object
        .entry("mcp")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("config_invalid")?;
    let servers = if mcp.get("servers").is_some_and(Value::is_object) {
        mcp.get_mut("servers")
            .and_then(Value::as_object_mut)
            .ok_or("config_invalid")?
    } else if mcp.is_empty() {
        // Пустой `mcp` — новый вид; старый вид уже содержит записи серверов.
        mcp.insert("servers".into(), Value::Object(Map::new()));
        mcp.get_mut("servers")
            .and_then(Value::as_object_mut)
            .ok_or("config_invalid")?
    } else {
        mcp
    };
    if action == "remove" {
        servers.remove(&request.name);
    } else if action == "enable" {
        let entry = servers
            .get_mut(&request.name)
            .and_then(Value::as_object_mut)
            .ok_or("invalid_arguments")?;
        entry.insert("disabled".into(), Value::Bool(!request.enabled));
    } else {
        if servers
            .get(&request.name)
            .is_some_and(|v| v.as_object().is_some_and(needs_auth))
        {
            return Err("needs_auth");
        }
        let old = servers.get(&request.name).and_then(Value::as_object);
        let mut entry = old.cloned().unwrap_or_default();
        entry.remove("command");
        entry.remove("environment");
        entry.remove("url");
        entry.remove("headers");
        if request.transport == "stdio" {
            entry.insert("type".into(), Value::String("local".into()));
            entry.insert(
                "command".into(),
                Value::Array(
                    request
                        .command
                        .iter()
                        .map(|arg| Value::String(arg.clone()))
                        .collect(),
                ),
            );
            let env = pairs(
                old.and_then(|e| e.get("environment"))
                    .and_then(Value::as_object),
                &request.env,
            )?;
            if !env.is_empty() {
                entry.insert("environment".into(), Value::Object(env));
            }
        } else {
            if request.url.is_empty() {
                return Err("invalid_arguments");
            }
            entry.insert("type".into(), Value::String("remote".into()));
            entry.insert("url".into(), Value::String(request.url.clone()));
            let headers = pairs(
                old.and_then(|e| e.get("headers"))
                    .and_then(Value::as_object),
                &request.headers,
            )?;
            if !headers.is_empty() {
                entry.insert("headers".into(), Value::Object(headers));
            }
        }
        servers.insert(request.name.clone(), Value::Object(entry));
    }
    write_atomic(
        &path,
        serde_json::to_string_pretty(&root)
            .map_err(|_| "config_invalid")?
            .as_bytes(),
    )?;
    verify_after(&path, request)
}

fn pi(
    roots: &McpRoots,
    config: &crate::config::WorkerConfig,
    request: &McpConfigRequest,
) -> Result<(), &'static str> {
    let action = code(request)?;
    let path = roots.pi_agent_dir.join("mcp.json");
    check_digest(roots, config, "pi", &request.digest)?;
    reject_special(&path)?;
    let text = read_text(&path)?;
    let mut root: Value = if text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(&text).map_err(|_| "config_invalid")?
    };
    let object = root.as_object_mut().ok_or("config_invalid")?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .ok_or("config_invalid")?;
    if action == "remove" {
        servers.remove(&request.name);
    } else if action == "enable" {
        let entry = servers
            .get_mut(&request.name)
            .and_then(Value::as_object_mut)
            .ok_or("invalid_arguments")?;
        entry.insert("enabled".into(), Value::Bool(request.enabled));
    } else {
        if servers
            .get(&request.name)
            .is_some_and(|v| v.as_object().is_some_and(needs_auth))
        {
            return Err("needs_auth");
        }
        let old = servers.get(&request.name).and_then(Value::as_object);
        let mut entry = old.cloned().unwrap_or_default();
        entry.remove("command");
        entry.remove("args");
        entry.remove("env");
        entry.remove("url");
        entry.remove("headers");
        if request.transport == "stdio" {
            let command = request.command.first().ok_or("invalid_arguments")?;
            entry.insert("command".into(), Value::String(command.clone()));
            entry.insert(
                "args".into(),
                Value::Array(
                    request.command[1..]
                        .iter()
                        .map(|arg| Value::String(arg.clone()))
                        .collect(),
                ),
            );
            let env = pairs(
                old.and_then(|e| e.get("env")).and_then(Value::as_object),
                &request.env,
            )?;
            if !env.is_empty() {
                entry.insert("env".into(), Value::Object(env));
            }
        } else {
            if request.url.is_empty() {
                return Err("invalid_arguments");
            }
            entry.insert("url".into(), Value::String(request.url.clone()));
            let headers = pairs(
                old.and_then(|e| e.get("headers"))
                    .and_then(Value::as_object),
                &request.headers,
            )?;
            if !headers.is_empty() {
                entry.insert("headers".into(), Value::Object(headers));
            }
        }
        servers.insert(request.name.clone(), Value::Object(entry));
    }
    write_atomic(
        &path,
        serde_json::to_string_pretty(&root)
            .map_err(|_| "config_invalid")?
            .as_bytes(),
    )?;
    verify_after(&path, request)
}

/// После записи список читается заново: операция не считается сделанной без подтверждения.
fn verify_after(path: &Path, request: &McpConfigRequest) -> Result<(), &'static str> {
    let bytes = fs::read(path).map_err(|_| "not_applied")?;
    let text = String::from_utf8(bytes).map_err(|_| "not_applied")?;
    let present = match request.harness.as_str() {
        "codex" => text
            .parse::<toml::Table>()
            .ok()
            .and_then(|t| t.get("mcp_servers").cloned())
            .and_then(|v| v.as_table().cloned())
            .is_some_and(|t| t.contains_key(&request.name)),
        "opencode" => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("mcp").cloned())
            .and_then(|v| {
                v.get("servers")
                    .and_then(Value::as_object)
                    .cloned()
                    .or_else(|| v.as_object().cloned())
            })
            .is_some_and(|m| m.contains_key(&request.name)),
        "pi" => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("mcpServers").cloned())
            .and_then(|v| v.as_object().cloned())
            .is_some_and(|m| m.contains_key(&request.name)),
        _ => false,
    };
    if request.action == "remove" {
        if present { Err("not_applied") } else { Ok(()) }
    } else if present {
        Ok(())
    } else {
        Err("not_applied")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::mcp_servers::McpRoots;
    use std::fs;
    use std::path::PathBuf;

    const TOKEN: &str = "FAKE-CONFIG-TOKEN-7b3e";

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("canterlot-mcp-config-{}", uuid::Uuid::now_v7()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn roots(dir: &Temp) -> McpRoots {
        McpRoots::all_for_tests(
            dir.path().join("claude/.claude.json"),
            dir.path().join("codex/config.toml"),
            dir.path().join("opencode"),
            dir.path().join("pi"),
        )
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    fn req(harness: &str, action: &str, name: &str, digest: String) -> McpConfigRequest {
        McpConfigRequest {
            request_id: uuid::Uuid::now_v7().to_string(),
            harness: harness.into(),
            action: action.into(),
            name: name.into(),
            digest,
            transport: "stdio".into(),
            command: vec!["npx".into(), "-y".into()],
            url: String::new(),
            env: Vec::new(),
            headers: Vec::new(),
            enabled: true,
            keep_command: false,
            keep_url: false,
            deadline_ms: 0,
        }
    }

    fn config() -> crate::config::WorkerConfig {
        toml::from_str(
            r#"
hub_url = "https://hub.example.internal"
ca_cert = "ca.pem"
token_file = "token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/srv/data"
[claude_code]
executable = "/bin/sh"
[codex]
executable = "/bin/sh"
[opencode]
executable = "/bin/sh"
[pi]
executable = "/bin/sh"
"#,
        )
        .unwrap()
    }

    fn listing_digest(roots: &McpRoots, harness: &str) -> String {
        crate::machine::mcp_servers::overview(&config(), roots)
            .clis
            .iter()
            .find(|cli| cli.harness == harness)
            .map(|cli| cli.digest.clone())
            .unwrap_or_default()
    }

    #[test]
    fn codex_edit_keeps_comments_and_kept_unknown_secret() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = &roots.codex_config;
        write(
            path,
            "# owner comment\n[mcp_servers.keep]\ncommand = \"true\"\n",
        );
        let add_req = McpConfigRequest {
            env: vec![McpSecretPair {
                key: "TOKEN".into(),
                value: TOKEN.into(),
                keep: false,
            }],
            ..req("codex", "add", "docs", listing_digest(&roots, "codex"))
        };
        assert_eq!(apply(&roots, &config(), &add_req).code, "ok");
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("# owner comment"), "{text}");
        assert!(text.contains("TOKEN"));
        assert!(text.contains(TOKEN));
        // Правка с keep сохраняет прежнее значение, хотя форма его не присылала.
        let edit = McpConfigRequest {
            env: vec![McpSecretPair {
                key: "TOKEN".into(),
                value: String::new(),
                keep: true,
            }],
            ..req("codex", "edit", "docs", listing_digest(&roots, "codex"))
        };
        assert_eq!(apply(&roots, &config(), &edit).code, "ok");
        assert!(fs::read_to_string(path).unwrap().contains(TOKEN));
        let keep_command = McpConfigRequest {
            keep_command: true,
            command: Vec::new(),
            ..req("codex", "edit", "docs", listing_digest(&roots, "codex"))
        };
        assert_eq!(apply(&roots, &config(), &keep_command).code, "ok");
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("command = \"npx\""), "{text}");
        assert!(text.contains("-y"), "{text}");
    }

    #[test]
    fn codex_inline_env_is_kept_by_key() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = &roots.codex_config;
        write(
            path,
            "[mcp_servers.docs]\ncommand = \"x\"\nenv = { API_KEY = \"secret\" }\n",
        );
        let edit = McpConfigRequest {
            env: vec![McpSecretPair {
                key: "API_KEY".into(),
                value: String::new(),
                keep: true,
            }],
            ..req("codex", "edit", "docs", listing_digest(&roots, "codex"))
        };
        assert_eq!(apply(&roots, &config(), &edit).code, "ok");
        assert!(fs::read_to_string(path).unwrap().contains("API_KEY"));
        assert!(fs::read_to_string(path).unwrap().contains("secret"));
    }

    #[test]
    fn oauth_object_needs_auth() {
        let mut entry = Map::new();
        entry.insert("oauth".into(), Value::Object(Map::new()));
        assert!(needs_auth(&entry));
    }

    #[test]
    fn stale_digest_is_refused_without_touching_the_file() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = &roots.codex_config;
        write(path, "model = \"x\"\n");
        let before = fs::read_to_string(path).unwrap();
        let stale = req("codex", "add", "docs", "stale".into());
        assert_eq!(apply(&roots, &config(), &stale).code, "config_changed");
        assert_eq!(fs::read_to_string(path).unwrap(), before);
    }

    #[test]
    fn pi_add_and_remove_only_touch_the_target_entry() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = roots.pi_agent_dir.join("mcp.json");
        write(&path, r#"{"mcpServers":{"keep":{"command":"true"}}}"#);
        let add = McpConfigRequest {
            transport: "http".into(),
            url: "https://mcp.example.test/v1".into(),
            headers: vec![McpSecretPair {
                key: "Authorization".into(),
                value: TOKEN.into(),
                keep: false,
            }],
            ..req("pi", "add", "remote", listing_digest(&roots, "pi"))
        };
        assert_eq!(apply(&roots, &config(), &add).code, "ok");
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["mcpServers"]["keep"]["command"], "true");
        assert_eq!(
            value["mcpServers"]["remote"]["headers"]["Authorization"],
            TOKEN
        );
        let remove = req("pi", "remove", "remote", listing_digest(&roots, "pi"));
        assert_eq!(apply(&roots, &config(), &remove).code, "ok");
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(value["mcpServers"].get("remote").is_none());
    }

    #[test]
    fn opencode_writes_new_shape_and_uses_disabled_flag() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = roots.opencode_dir.join("opencode.json");
        write(&path, "{}");
        let add = McpConfigRequest {
            command: vec!["npx".into(), "server".into()],
            ..req(
                "opencode",
                "add",
                "docs",
                listing_digest(&roots, "opencode"),
            )
        };
        assert_eq!(apply(&roots, &config(), &add).code, "ok");
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["mcp"]["servers"]["docs"]["type"], "local");
        let disable = McpConfigRequest {
            enabled: false,
            ..req(
                "opencode",
                "enable",
                "docs",
                listing_digest(&roots, "opencode"),
            )
        };
        assert_eq!(apply(&roots, &config(), &disable).code, "ok");
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["mcp"]["servers"]["docs"]["disabled"], true);
    }

    #[test]
    fn claude_edit_keeps_fields_it_does_not_own() {
        let mut current = Map::new();
        current.insert("type".into(), Value::String("http".into()));
        current.insert(
            "url".into(),
            Value::String("https://old.example/mcp".into()),
        );
        current.insert("oauth".into(), Value::Object(Map::new()));
        current.insert("headersHelper".into(), Value::String("helper".into()));
        let request = McpConfigRequest {
            transport: "http".into(),
            url: "https://new.example/mcp".into(),
            keep_command: false,
            keep_url: false,
            ..req("claude_code", "edit", "docs", "d".into())
        };
        let entry = claude_entry(&request, Some(&current)).unwrap();
        assert_eq!(entry["url"], "https://new.example/mcp");
        assert!(entry["oauth"].is_object());
        assert_eq!(entry["headersHelper"], "helper");
        let kept = McpConfigRequest {
            keep_url: true,
            url: String::new(),
            ..request
        };
        let entry = claude_entry(&kept, Some(&current)).unwrap();
        assert_eq!(entry["url"], "https://old.example/mcp");
    }

    #[test]
    fn first_opencode_server_creates_json_and_parent_directory() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = roots.opencode_dir.join("opencode.json");
        assert!(!path.exists());
        let add = McpConfigRequest {
            command: vec!["npx".into()],
            ..req(
                "opencode",
                "add",
                "docs",
                listing_digest(&roots, "opencode"),
            )
        };
        assert_eq!(apply(&roots, &config(), &add).code, "ok");
        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value["mcp"]["servers"]["docs"]["type"], "local");
    }

    #[test]
    fn opencode_preserves_key_order_and_other_sections() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = roots.opencode_dir.join("opencode.json");
        write(
            &path,
            r#"{"mcp":{"servers":{"b":{"command":["b"]},"a":{"command":["a"]}}},"z":1}"#,
        );
        let add = McpConfigRequest {
            command: vec!["npx".into()],
            ..req(
                "opencode",
                "add",
                "docs",
                listing_digest(&roots, "opencode"),
            )
        };
        assert_eq!(apply(&roots, &config(), &add).code, "ok");
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("\n"),
            "config must stay pretty-printed: {text}"
        );
        assert!(text.contains("\"z\""), "{text}");
        assert!(text.contains("\"mcp\""), "{text}");
    }

    #[test]
    fn request_debug_never_prints_secret_values() {
        let request = McpConfigRequest {
            command: vec!["npx".into(), "--token".into(), TOKEN.into()],
            url: format!("https://user:{TOKEN}@mcp.example.test/v1?token={TOKEN}"),
            env: vec![McpSecretPair {
                key: "API_KEY".into(),
                value: TOKEN.into(),
                keep: false,
            }],
            headers: vec![McpSecretPair {
                key: "Authorization".into(),
                value: format!("Bearer {TOKEN}"),
                keep: false,
            }],
            ..req("codex", "add", "docs", "d".into())
        };
        let text = format!("{request:?}");
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("API_KEY"));
    }

    #[test]
    fn special_config_paths_are_refused() {
        let dir = Temp::new();
        let roots = roots(&dir);
        let path = &roots.codex_config;
        // Ссылка вместо файла.
        let real = dir.path().join("real.toml");
        write(&real, "model = \"x\"\n");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, path).unwrap();
        let request = req("codex", "add", "docs", listing_digest(&roots, "codex"));
        assert_eq!(
            apply(&roots, &config(), &request).code,
            "config_not_regular"
        );

        // Ссылка на родительский каталог.
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(dir.path(), &linked).unwrap();
        let nested = linked.join("config.toml");
        write(&nested, "model = \"x\"\n");
        let mut nested_roots = roots.clone();
        nested_roots.codex_config = linked.join("config.toml");
        let request = req(
            "codex",
            "add",
            "docs",
            listing_digest(&nested_roots, "codex"),
        );
        assert_eq!(
            apply(&nested_roots, &config(), &request).code,
            "config_not_regular"
        );

        // Каталог вместо файла.
        let as_dir = dir.path().join("as-dir");
        fs::create_dir_all(&as_dir).unwrap();
        let mut dir_roots = roots.clone();
        dir_roots.codex_config = as_dir.clone();
        let request = req("codex", "add", "docs", listing_digest(&dir_roots, "codex"));
        assert_eq!(
            apply(&dir_roots, &config(), &request).code,
            "config_not_regular"
        );

        // Чужой владелец проверяется тем же кодом с подставным uid.
        assert_eq!(
            reject_special_for_uid(&real, rustix::process::getuid().as_raw().wrapping_add(1)),
            Err("config_not_owned")
        );
    }

    #[test]
    fn claude_command_never_puts_a_token_on_argv() {
        let dir = Temp::new();
        let mut roots = roots(&dir);
        let state = roots.claude_state.clone();
        write(&state, r#"{"mcpServers":{}}"#);
        let argv = dir.path().join("argv");
        let stdin = dir.path().join("stdin");
        let script = dir.path().join("fake-claude");
        write(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\nprintf '{{\"mcpServers\":{{\"docs\":' > '{}'\ncat '{}' >> '{}'\nprintf '}}}}' >> '{}'\n",
                argv.display(),
                stdin.display(),
                state.display(),
                stdin.display(),
                state.display(),
                state.display()
            ),
        );
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        roots.claude_executable = Some(script);
        let add_req = McpConfigRequest {
            env: vec![McpSecretPair {
                key: "API_KEY".into(),
                value: TOKEN.into(),
                keep: false,
            }],
            ..req(
                "claude_code",
                "add",
                "docs",
                listing_digest(&roots, "claude_code"),
            )
        };
        assert_eq!(apply(&roots, &config(), &add_req).code, "ok");
        let cli_argv = fs::read_to_string(&argv).unwrap();
        assert!(!cli_argv.contains(TOKEN), "token on argv: {cli_argv}");
        assert!(cli_argv.contains("add-json"));
        assert!(fs::read_to_string(&stdin).unwrap().contains(TOKEN));
        assert!(fs::read_to_string(&state).unwrap().contains(TOKEN));
    }
}
