//! Каталог Pi: модели с уровнями рассуждений и команды из одноразовой RPC-пробы.
//!
//! Ответ `get_available_models` несёт полное описание моделей, включая `baseUrl`; наружу и в
//! журнал выходят только перечисленные поля. Проба идёт через загрузчик canterlot с отдельным
//! каталогом агента: вход владельца и модели — ссылки, настройки — свои.

use std::{
    collections::HashMap,
    ffi::OsString,
    fmt, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
};

pub mod live;
pub mod session_commands;

use crate::{
    adapter::{
        InstructionMode, InstructionSpec,
        cli_version::CliVersion,
        opencode::catalog::pattern_parts,
        pi::{
            PiAssets, PiInstall, agentdir, launch_command, owner_agent_dir, process::ExecLayout,
            resolve, version, write_assets,
        },
    },
    config::PiConfig,
    machine::slash_catalog::{CatalogEntry, EntryKind},
};

/// Срок готовности и ответа пробы: старт Pi около секунды, расширения могут быть медленнее.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Срок мягкой остановки после EOF.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// Модель каталога машины: идентификатор `provider/id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiModel {
    pub id: String,
    pub title: String,
    pub efforts: Vec<String>,
    pub default_effort: String,
    pub images: bool,
    pub context_window: Option<u64>,
}

/// Команда или навык, которые Pi перечислил в `get_commands`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub kind: EntryKind,
    pub argument_hint: String,
}

/// Успешная проба: установка, модели и команды.
#[derive(Clone, PartialEq, Eq)]
pub struct PiCatalog {
    pub version: CliVersion,
    pub install: PiInstall,
    pub models: Vec<PiModel>,
    pub commands: Vec<SlashCommand>,
}

impl fmt::Debug for PiCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PiCatalog")
            .field("version", &self.version)
            .field("models", &self.models.len())
            .field("commands", &self.commands.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum PiProbeError {
    /// Процесс не запустился.
    Spawn(String),
    /// Проба не уложилась в срок.
    Timeout,
    /// Процесс закрыл stdout до ответа.
    Closed,
    /// Команда отказала.
    Refused(String),
    Io(String),
}

impl fmt::Display for PiProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(reason) => write!(f, "pi probe failed to start: {reason}"),
            Self::Timeout => write!(f, "pi probe timed out"),
            Self::Closed => write!(f, "pi probe process closed before the answer"),
            Self::Refused(reason) => write!(f, "pi probe command refused: {reason}"),
            Self::Io(reason) => write!(f, "pi probe I/O failed: {reason}"),
        }
    }
}

impl std::error::Error for PiProbeError {}

/// Версия для карточки: проверенный выпуск или более новый без проверки.
fn cli_version(install: &PiInstall) -> CliVersion {
    if version::VERIFIED_VERSIONS.contains(&install.version) {
        CliVersion::Verified(install.version_label.clone())
    } else {
        CliVersion::UntestedNewer(install.version_label.clone())
    }
}

fn match_filter(pattern: &str, id: &str) -> bool {
    match pattern_parts(pattern) {
        None => false,
        Some((true, true, core)) => id.contains(core),
        Some((true, false, core)) => id.ends_with(core),
        Some((false, true, core)) => id.starts_with(core),
        Some((false, false, core)) => id == core,
    }
}

fn selected(id: &str, filters: &[String]) -> bool {
    filters.is_empty() || filters.iter().any(|pattern| match_filter(pattern, id))
}

/// Одинаковые названия разных провайдеров получают подпись провайдера.
fn disambiguate(entries: &mut [PiModel]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries.iter() {
        *counts.entry(entry.title.clone()).or_insert(0) += 1;
    }
    for entry in entries.iter_mut() {
        if counts.get(&entry.title).copied().unwrap_or(0) > 1 {
            let provider = entry
                .id
                .split_once('/')
                .map_or("", |(provider, _)| provider);
            entry.title.push_str(&format!(" · {provider}"));
        }
    }
}

/// Разбор ответа `get_available_models` с уровнями и фильтром конфигурации.
pub fn parse_models(
    models: &[Value],
    levels: &HashMap<String, Vec<String>>,
    owner_default: Option<&str>,
    filters: &[String],
    preferred: Option<&str>,
) -> Vec<PiModel> {
    let mut entries: Vec<PiModel> = models
        .iter()
        .filter_map(|model| {
            let provider = model.get("provider")?.as_str()?;
            let id = model.get("id")?.as_str()?;
            let qualified = format!("{provider}/{id}");
            if !selected(&qualified, filters) {
                return None;
            }
            let title = model
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&qualified)
                .to_owned();
            let mut efforts = levels.get(&qualified).cloned().unwrap_or_default();
            if efforts.is_empty() {
                efforts.push("off".to_owned());
            }
            let default_effort = owner_default
                .filter(|level| efforts.iter().any(|effort| effort == level))
                .or_else(|| efforts.first().map(String::as_str))
                .unwrap_or("off")
                .to_owned();
            let images = model
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|input| input.iter().any(|kind| kind == "image"));
            Some(PiModel {
                id: qualified,
                title,
                efforts,
                default_effort,
                images,
                context_window: model.get("contextWindow").and_then(Value::as_u64),
            })
        })
        .collect();
    if let Some(preferred) = preferred
        && entries.iter().any(|entry| entry.id == preferred)
    {
        entries.sort_by_key(|entry| entry.id != preferred);
    }
    disambiguate(&mut entries);
    entries
}

pub fn parse_levels(reply: &Value) -> Vec<String> {
    reply["data"]["levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn clean_name(name: &str) -> Option<String> {
    let name = name.trim().trim_start_matches('/');
    if name.is_empty() || name.len() > 64 || name.contains(char::is_whitespace) {
        return None;
    }
    Some(name.to_owned())
}

fn is_gate_command(path: &str) -> bool {
    path.rsplit('/').next() == Some("canterlot-pi-gate.mjs")
}

/// Разбор ответа `get_commands`: шаблоны и команды расширений — команды, навыки — `skill:<n>`.
pub fn parse_commands(reply: &Value) -> Vec<SlashCommand> {
    let mut out = Vec::new();
    for command in reply["data"]["commands"].as_array().into_iter().flatten() {
        let Some(raw_name) = command.get("name").and_then(Value::as_str) else {
            continue;
        };
        let source = command.get("source").and_then(Value::as_str).unwrap_or("");
        let kind = if source == "skill" {
            EntryKind::Skill
        } else {
            EntryKind::Command
        };
        let name = if kind == EntryKind::Skill && !raw_name.starts_with("skill:") {
            format!("skill:{raw_name}")
        } else {
            raw_name.to_owned()
        };
        let Some(name) = clean_name(&name) else {
            continue;
        };
        let path = command
            .pointer("/sourceInfo/path")
            .and_then(Value::as_str)
            .unwrap_or("");
        if is_gate_command(path) {
            continue;
        }
        out.push(SlashCommand {
            name,
            description: command
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            kind,
            argument_hint: String::new(),
        });
    }
    out
}

/// Настройки владельца, разрешённые для каталога агента, плюс выбор модели и уровень
/// рассуждений по умолчанию: пробе нужен именно уровень владельца, а не сессии.
fn probe_settings(owner: &Path) -> std::io::Result<Value> {
    let owner_settings = match fs::read(owner.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut settings =
        agentdir::filter_settings(owner_settings.as_ref(), agentdir::SETTINGS_ALLOWLIST);
    if let (Some(target), Some(source)) = (
        settings.as_object_mut(),
        owner_settings.as_ref().and_then(Value::as_object),
    ) {
        for key in ["defaultProvider", "defaultModel", "defaultThinkingLevel"] {
            if let Some(value) = source.get(key) {
                target.insert(key.to_owned(), value.clone());
            }
        }
    }
    Ok(settings)
}

/// Ссылки на вход владельца и его ресурсы; настройки и сессии — свои.
pub(super) fn assemble_probe_agent(owner: &Path, work: &Path) -> std::io::Result<PathBuf> {
    let layout = ExecLayout {
        exec_dir: work.to_owned(),
        agent_dir: work.join("agent"),
        tmp: work.join("tmp"),
        workdir: work.to_owned(),
    };
    let plan = agentdir::AgentDirPlan {
        owner_trust: false,
        instructions: InstructionSpec {
            mode: InstructionMode::Clean,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        },
        settings_allowlist: agentdir::SETTINGS_ALLOWLIST,
        mcp: None,
    };
    agentdir::assemble(owner, &layout, &plan)?;
    let settings = probe_settings(owner)?;
    let bytes = serde_json::to_vec(&settings).map_err(std::io::Error::other)?;
    fs::write(layout.agent_dir.join("settings.json"), bytes)?;
    Ok(layout.agent_dir)
}

pub(super) struct ProbeSession {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u32,
}

impl ProbeSession {
    pub(super) async fn start(
        install: &PiInstall,
        assets: &PiAssets,
        work: &Path,
        agent: &Path,
        extra: &[OsString],
    ) -> Result<Self, PiProbeError> {
        let mut args: Vec<OsString> = vec![
            "--agent-dir".into(),
            agent.into(),
            "--session-dir".into(),
            work.join("sessions").into_os_string(),
            "--no-session".into(),
            "--no-mcp".into(),
            "--no-approve".into(),
        ];
        args.extend_from_slice(extra);
        let mut command = launch_command(install, assets, &args);
        command
            .env("HOME", work.join("home"))
            .env("XDG_DATA_HOME", work.join("home/.local/share"))
            .env("TMPDIR", work.join("tmp"))
            .current_dir(work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|error| PiProbeError::Spawn(error.to_string()))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Ok(Self {
            child,
            stdin: Some(stdin),
            lines: BufReader::new(stdout).lines(),
            next_id: 0,
        })
    }

    async fn request(&mut self, kind: &str, body: Value) -> Result<Value, PiProbeError> {
        self.next_id += 1;
        let id = format!("probe_{}", self.next_id);
        let mut frame = if body.is_object() {
            body
        } else {
            serde_json::json!({})
        };
        frame["id"] = id.clone().into();
        frame["type"] = kind.into();
        let stdin = self.stdin.as_mut().expect("stdin open");
        let mut line = frame.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| PiProbeError::Io(error.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|error| PiProbeError::Io(error.to_string()))?;
        loop {
            let line = tokio::time::timeout(PROBE_TIMEOUT, self.lines.next_line())
                .await
                .map_err(|_| PiProbeError::Timeout)?
                .map_err(|error| PiProbeError::Io(error.to_string()))?
                .ok_or(PiProbeError::Closed)?;
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] == "response" && frame["id"] == id.as_str() {
                if frame["success"] == true {
                    return Ok(frame);
                }
                let reason = frame["error"].as_str().unwrap_or("unknown error");
                return Err(PiProbeError::Refused(reason.to_owned()));
            }
        }
    }

    /// Следующий кадр stdout; строки не в JSON пропускаются. Срок задаёт вызывающий.
    pub(super) async fn next_frame(&mut self) -> Result<Value, PiProbeError> {
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .map_err(|error| PiProbeError::Io(error.to_string()))?
                .ok_or(PiProbeError::Closed)?;
            if let Ok(frame) = serde_json::from_str(&line) {
                return Ok(frame);
            }
        }
    }

    pub(super) async fn close(mut self) {
        drop(self.stdin.take());
        if tokio::time::timeout(EXIT_GRACE, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
    }
}

pub(super) fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub(super) fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Проба каталога: модели, уровни и команды. `work` — временный каталог исполнения.
pub async fn probe(
    cfg: &PiConfig,
    install: &PiInstall,
    work: &Path,
) -> Result<PiCatalog, PiProbeError> {
    fs::create_dir_all(work.join("home/.local/share"))
        .map_err(|error| PiProbeError::Io(error.to_string()))?;
    fs::create_dir_all(work.join("tmp")).map_err(|error| PiProbeError::Io(error.to_string()))?;
    let owner = owner_agent_dir(cfg, &home(), &env);
    let agent =
        assemble_probe_agent(&owner, work).map_err(|error| PiProbeError::Io(error.to_string()))?;
    let assets =
        write_assets(&work.join("exec")).map_err(|error| PiProbeError::Io(error.to_string()))?;
    let mut session = ProbeSession::start(install, &assets, work, &agent, &[]).await?;

    let state = session.request("get_state", Value::Null).await?;
    let owner_default = state["data"]["thinkingLevel"].as_str().map(str::to_owned);

    let models_reply = session.request("get_available_models", Value::Null).await?;
    let raw_models = models_reply["data"]["models"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut levels = HashMap::new();
    for model in raw_models.iter() {
        let provider = model["provider"].as_str().unwrap_or_default();
        let id = model["id"].as_str().unwrap_or_default();
        let qualified = format!("{provider}/{id}");
        if !selected(&qualified, &cfg.models) {
            continue;
        }
        let set = session
            .request(
                "set_model",
                serde_json::json!({"provider": provider, "modelId": id}),
            )
            .await;
        if set.is_ok()
            && let Ok(reply) = session
                .request("get_available_thinking_levels", Value::Null)
                .await
        {
            levels.insert(qualified, parse_levels(&reply));
        }
    }
    let commands = match session.request("get_commands", Value::Null).await {
        Ok(reply) => parse_commands(&reply),
        Err(_) => Vec::new(),
    };
    session.close().await;

    Ok(PiCatalog {
        version: cli_version(install),
        install: install.clone(),
        models: parse_models(
            &raw_models,
            &levels,
            owner_default.as_deref(),
            &cfg.models,
            cfg.default_model.as_deref(),
        ),
        commands,
    })
}

/// Короткая проба только команд для каталога машины; `None` — проба не удалась.
pub async fn catalog_probe(cfg: &PiConfig, data_dir: &Path) -> Option<Vec<CatalogEntry>> {
    let install = resolve(cfg, &home(), &env).ok()?;
    let work = data_dir.join(format!("pi-probe-{}", uuid::Uuid::now_v7().simple()));
    let result = probe(cfg, &install, &work).await;
    let _ = fs::remove_dir_all(&work);
    let catalog = result.ok()?;
    Some(
        catalog
            .commands
            .into_iter()
            .map(|command| CatalogEntry {
                name: command.name,
                description: command.description,
                kind: command.kind,
                argument_hint: command.argument_hint,
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PROBE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/stage0/evidence/pi/probe.jsonl"
    ));

    fn frames() -> Vec<Value> {
        PROBE
            .lines()
            .filter(|line| !line.starts_with("> "))
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn response(command: &str) -> Value {
        frames()
            .into_iter()
            .find(|frame| frame["type"] == "response" && frame["command"] == command)
            .unwrap_or_else(|| panic!("no response for {command}"))
    }

    fn fixture_models(owner_default: Option<&str>, filters: &[String]) -> Vec<PiModel> {
        let models = response("get_available_models")["data"]["models"]
            .as_array()
            .cloned()
            .unwrap();
        let all = frames();
        let mut levels: HashMap<String, Vec<String>> = HashMap::new();
        let mut current = String::new();
        for frame in all {
            if frame["type"] != "response" {
                continue;
            }
            match frame["command"].as_str() {
                Some("set_model") => {
                    current = format!(
                        "{}/{}",
                        frame["data"]["provider"].as_str().unwrap_or_default(),
                        frame["data"]["id"].as_str().unwrap_or_default()
                    );
                }
                Some("get_available_thinking_levels") => {
                    levels.insert(current.clone(), parse_levels(&frame));
                }
                _ => {}
            }
        }
        parse_models(&models, &levels, owner_default, filters, None)
    }

    #[test]
    fn models_are_filtered_by_config_globs() {
        let found = fixture_models(None, &["mock/*".to_owned()]);
        let ids: Vec<&str> = found.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["mock/m"]);
        let all = fixture_models(None, &[]);
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn efforts_come_from_levels_and_default_follows_owner_setting() {
        let found = fixture_models(Some("low"), &[]);
        assert_eq!(
            found[0].efforts,
            ["off", "minimal", "low", "medium", "high"]
        );
        assert_eq!(found[0].default_effort, "low");
        let default = fixture_models(None, &[]);
        assert_eq!(default[0].default_effort, "off");
        let other = found.iter().find(|model| model.id == "other/x").unwrap();
        assert_eq!(other.efforts, ["off"], "a model without reasoning");
    }

    #[test]
    fn images_follow_input_and_titles_disambiguate() {
        let found = fixture_models(None, &[]);
        assert!(found[0].images);
        assert!(!found[1].images);
        assert_eq!(found[0].title, "Shared · mock");
        assert_eq!(found[1].title, "Shared · other");
        assert_eq!(found[0].context_window, Some(32000));
        assert_eq!(found[1].context_window, Some(16000));
    }

    #[test]
    fn commands_parse_prompts_skills_extensions_and_skip_gate() {
        let found = parse_commands(&response("get_commands"));
        assert!(found.iter().any(|command| command.name == "labping"
            && command.kind == EntryKind::Command
            && command.description.contains("Stage0")));
        let skill = found
            .iter()
            .find(|command| command.name == "skill:labskill")
            .expect("skill command");
        assert_eq!(skill.kind, EntryKind::Skill);
        assert!(found.iter().any(|command| command.name == "llama"));

        let reply = json!({"data": {"commands": [
            {"name": "gateone", "source": "extension",
             "sourceInfo": {"path": "/srv/pi-test/exec/canterlot-pi-gate.mjs"}},
            {"name": "extone", "description": "Extension command", "source": "extension",
             "sourceInfo": {"path": "/srv/pi-test/exec/other.mjs"}},
            {"name": "plain", "source": "skill", "sourceInfo": {"path": "/srv/pi-test/skills/plain/SKILL.md"}},
        ]}});
        let parsed = parse_commands(&reply);
        let names: Vec<&str> = parsed.iter().map(|command| command.name.as_str()).collect();
        assert_eq!(names, ["extone", "skill:plain"]);
    }

    #[test]
    fn probe_settings_carry_the_owner_thinking_default() {
        let owner = tempfile::TempDir::new().unwrap();
        std::fs::write(
            owner.path().join("settings.json"),
            json!({
                "defaultProvider": "mock",
                "defaultModel": "m",
                "defaultThinkingLevel": "off",
                "steeringMode": "all",
                "secretKey": "not copied",
            })
            .to_string(),
        )
        .unwrap();
        let settings = probe_settings(owner.path()).unwrap();
        assert_eq!(settings["defaultThinkingLevel"], "off");
        assert_eq!(settings["defaultProvider"], "mock");
        assert_eq!(settings["defaultModel"], "m");
        assert_eq!(settings["steeringMode"], "all");
        assert!(settings.get("secretKey").is_none());

        let models = vec![json!({
            "provider": "mock",
            "id": "m",
            "name": "Mock",
            "input": ["text"],
            "contextWindow": 1000,
        })];
        let levels = HashMap::from([(
            "mock/m".to_owned(),
            vec!["off".to_owned(), "low".to_owned()],
        )]);
        let parsed = parse_models(
            &models,
            &levels,
            settings["defaultThinkingLevel"].as_str(),
            &[],
            None,
        );
        assert_eq!(parsed[0].default_effort, "off");

        let empty = tempfile::TempDir::new().unwrap();
        assert_eq!(probe_settings(empty.path()).unwrap(), json!({}));
    }

    #[test]
    fn refused_response_is_an_error_not_an_empty_catalog() {
        let error = PiProbeError::Refused("Model not found: x/y".into());
        assert!(error.to_string().contains("Model not found"));
        assert!(!format!("{:?}", cli_version(&fake_install())).contains("/srv"));
    }

    fn fake_install() -> PiInstall {
        PiInstall {
            package_dir: PathBuf::from("/srv/pi-test/pi-coding-agent"),
            node: PathBuf::from("/usr/bin/node"),
            version: (1, 7, 0),
            version_label: "1.7.0".into(),
            method: crate::machine::cli_versions::InstallMethod::Native,
        }
    }
}
