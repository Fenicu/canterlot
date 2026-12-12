//! Каталог агента Pi на одно исполнение: ссылки на логины, модели и ресурсы
//! владельца, свои `settings.json` и файлы инструкций. Каталог владельца только
//! читается: здесь не создаётся, не удаляется и не меняется ни одна его запись.

use crate::adapter::{InstructionMode, InstructionSpec};
use serde_json::{Map, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::Path;

/// Ключи `settings.json`, которые переносятся из каталога владельца. Только
/// поведение, без моделей, провайдеров и уровней рассуждений: их задаёт canterlot
/// или сам Pi в этом каталоге. Источник — Pi `docs/settings.md`.
pub const SETTINGS_ALLOWLIST: &[&str] = &[
    // «Interaction»: очереди подсказок и доверие проекту.
    "steeringMode",
    "followUpMode",
    "defaultProjectTrust",
    // «Tools»: набор инструментов и режим codemode.
    "defaultTools",
    "codemode.mode",
    "codemode.inlineBudget",
    // «Sessions and context» → «Compaction» и «Branch summaries».
    "compaction.enabled",
    "compaction.reserveTokens",
    "compaction.keepRecentTokens",
    "branchSummary.reserveTokens",
    "branchSummary.skipPrompt",
    // «Resources»: пути ресурсов владельца; относительные идут от каталога агента,
    // а каталоги ресурсов здесь — ссылки на каталог владельца.
    "packages",
    "extensions",
    "skills",
    "prompts",
    "themes",
    "enableSkillCommands",
    // «Network and retries».
    "transport",
    "httpIdleTimeoutMs",
    "websocketConnectTimeoutMs",
    "retry.enabled",
    "retry.maxRetries",
    "retry.baseDelayMs",
    "retry.maxAgentDelayMs",
    "retry.provider.timeoutMs",
    "retry.provider.maxRetries",
    "retry.provider.maxRetryDelayMs",
    // «Shell».
    "shellPath",
    "shellCommandPrefix",
    "npmCommand",
    // «Terminal and display» → «images»: поведение картинок, не оформление.
    "images.autoResize",
    "images.blockImages",
    // Кэш промптов влияет на стоимость, но не на выбор модели.
    "cacheWarming",
];

/// Записи, которыми распоряжается canterlot при каждой сборке каталога.
const MANAGED: &[&str] = &[
    "auth.json",
    "models.json",
    "models-store.json",
    "settings.json",
    "AGENTS.md",
    "CLAUDE.md",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
    "trust.json",
    "mcp.json",
    "extensions",
    "skills",
    "prompts",
    "themes",
    "packages",
];

/// Каталоги ресурсов владельца, которые видны агенту как есть.
const RESOURCES: &[&str] = &["extensions", "skills", "prompts", "themes", "packages"];

/// Файлы инструкций, которые в режиме «Как у владельца» остаются его файлами.
const CONTEXT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", "SYSTEM.md", "APPEND_SYSTEM.md"];

/// Что собрать в каталоге агента на это исполнение.
pub struct AgentDirPlan {
    /// Ссылать `trust.json` владельца: только режим «Как у владельца» и не изолированная сессия.
    pub owner_trust: bool,
    pub instructions: InstructionSpec,
    pub settings_allowlist: &'static [&'static str],
    /// Серверы MCP: `None` — файл не нужен (тесты сборки каталога).
    pub mcp: Option<super::mcp::McpPlan>,
}

impl AgentDirPlan {
    /// План по умолчанию: доверие владельца, его инструкции, полный список ключей.
    pub fn owner(instructions: InstructionSpec) -> Self {
        Self {
            owner_trust: true,
            instructions,
            settings_allowlist: SETTINGS_ALLOWLIST,
            mcp: None,
        }
    }
}

fn remove_managed(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || meta.is_file() => fs::remove_file(path),
        Ok(_) => fs::remove_dir_all(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn link_if_exists(owner: &Path, agent: &Path, name: &str) -> io::Result<bool> {
    let target = owner.join(name);
    if !target.exists() {
        return Ok(false);
    }
    symlink(&target, agent.join(name))?;
    Ok(true)
}

fn copy_private(from: &Path, to: &Path) -> io::Result<()> {
    let bytes = fs::read(from)?;
    write_private(to, &bytes)
}

/// Атомарная запись: каталог агента не должен показывать половину файла.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings".into());
    let temporary = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    drop(file);
    fs::rename(&temporary, path)
}

fn insert_at(target: &mut Map<String, Value>, parts: &[&str], value: &Value) {
    let Some((first, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        target.insert((*first).to_owned(), value.clone());
        return;
    }
    let entry = target
        .entry((*first).to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(map) = entry.as_object_mut() {
        insert_at(map, rest, value);
    }
}

/// Настройки владельца без того, чего нет в списке: неизвестные и вложенные ключи
/// отбрасываются, значения разрешённых переносятся как есть.
pub fn filter_settings(owner: Option<&Value>, allowlist: &[&str]) -> Value {
    let mut out = Map::new();
    let Some(owner) = owner else {
        return Value::Object(out);
    };
    for key in allowlist {
        let parts: Vec<&str> = key.split('.').collect();
        let mut value = owner;
        let mut found = true;
        for part in &parts {
            match value.get(part) {
                Some(next) => value = next,
                None => {
                    found = false;
                    break;
                }
            }
        }
        if found {
            insert_at(&mut out, &parts, value);
        }
    }
    Value::Object(out)
}

/// Собрать каталог агента и `tmp` исполнения. Повторный вызов идемпотентен:
/// записи canterlot заменяются, остальные файлы Pi (журналы, кэши) остаются.
pub fn assemble(
    owner: &Path,
    layout: &super::process::ExecLayout,
    plan: &AgentDirPlan,
) -> io::Result<super::mcp::McpReport> {
    for dir in [&layout.agent_dir, &layout.tmp] {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    for name in MANAGED {
        remove_managed(&layout.agent_dir.join(name))?;
    }

    // Логины и модели: ссылка, иначе Pi создаст свои файлы в этом каталоге.
    link_if_exists(owner, &layout.agent_dir, "auth.json")?;
    link_if_exists(owner, &layout.agent_dir, "models.json")?;
    // Записываемый кэш моделей: копия, чтобы сессия не меняла кэш владельца.
    if owner.join("models-store.json").is_file() {
        copy_private(
            &owner.join("models-store.json"),
            &layout.agent_dir.join("models-store.json"),
        )?;
    }
    for name in RESOURCES {
        link_if_exists(owner, &layout.agent_dir, name)?;
    }

    match plan.instructions.mode {
        InstructionMode::Owner => {
            for name in CONTEXT_FILES {
                link_if_exists(owner, &layout.agent_dir, name)?;
            }
        }
        // «Без инструкций» и пресет идут с `--no-context-files`: файлы каталога
        // агента Pi не читает, а разрешённый контекст и текст пресета воркер
        // передаёт через `--append-system-prompt` (см. `context`).
        InstructionMode::Clean | InstructionMode::Preset => {}
    }
    if plan.owner_trust {
        link_if_exists(owner, &layout.agent_dir, "trust.json")?;
    }

    let owner_settings = match fs::read(owner.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let settings = filter_settings(owner_settings.as_ref(), plan.settings_allowlist);
    let text = serde_json::to_vec(&settings).map_err(io::Error::other)?;
    write_private(&layout.agent_dir.join("settings.json"), &text)?;
    let report = match &plan.mcp {
        Some(mcp) => super::mcp::write(owner, &layout.agent_dir, mcp)?,
        None => Default::default(),
    };
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::pi::process::ExecLayout;
    use crate::adapter::pi::sessions::session_root;
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn instructions(mode: InstructionMode) -> InstructionSpec {
        InstructionSpec {
            mode,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        }
    }

    fn plan(owner_trust: bool) -> AgentDirPlan {
        AgentDirPlan {
            owner_trust,
            instructions: instructions(InstructionMode::Owner),
            settings_allowlist: SETTINGS_ALLOWLIST,
            mcp: None,
        }
    }

    fn owner_dir(root: &Path) -> PathBuf {
        let owner = root.join("owner");
        for name in ["extensions", "skills", "prompts", "themes", "packages"] {
            fs::create_dir_all(owner.join(name)).unwrap();
        }
        fs::write(owner.join("auth.json"), "{}").unwrap();
        fs::write(owner.join("models.json"), "{\"providers\":{}}").unwrap();
        fs::write(owner.join("models-store.json"), "{\"cache\":1}").unwrap();
        fs::write(owner.join("trust.json"), "{}").unwrap();
        fs::write(owner.join("AGENTS.md"), "owner instructions").unwrap();
        fs::write(owner.join("CLAUDE.md"), "owner claude").unwrap();
        fs::write(owner.join("SYSTEM.md"), "owner system").unwrap();
        fs::write(owner.join("APPEND_SYSTEM.md"), "owner append").unwrap();
        fs::write(
            owner.join("settings.json"),
            json!({
                "steeringMode": "all",
                "defaultProvider": "owner-provider",
                "defaultModel": "owner-model",
                "defaultThinkingLevel": "high",
                "unknownKey": true,
            })
            .to_string(),
        )
        .unwrap();
        owner
    }

    fn layout(root: &Path, name: &str) -> ExecLayout {
        ExecLayout::new(root.join(name), root.join("work"))
    }

    #[test]
    fn links_and_generated_files_follow_spec_table() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();

        for name in [
            "auth.json",
            "models.json",
            "extensions",
            "skills",
            "prompts",
            "themes",
            "packages",
            "AGENTS.md",
            "CLAUDE.md",
            "SYSTEM.md",
            "APPEND_SYSTEM.md",
            "trust.json",
        ] {
            let path = exec.agent_dir.join(name);
            assert!(
                fs::symlink_metadata(&path)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{name}"
            );
            assert_eq!(fs::read_link(&path).unwrap(), owner.join(name), "{name}");
        }
        for name in ["models-store.json", "settings.json"] {
            let path = exec.agent_dir.join(name);
            assert!(
                fs::symlink_metadata(&path).unwrap().file_type().is_file(),
                "{name}"
            );
        }
        assert_eq!(
            fs::read_to_string(exec.agent_dir.join("models-store.json")).unwrap(),
            "{\"cache\":1}"
        );
        assert!(exec.tmp.is_dir());
        let mode = fs::metadata(&exec.agent_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let mode = fs::metadata(exec.agent_dir.join("settings.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_models_file_created_after_the_first_assemble_is_linked() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        fs::remove_file(owner.join("models.json")).unwrap();
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();
        assert!(
            fs::symlink_metadata(exec.agent_dir.join("models.json")).is_err(),
            "a missing owner file must not be linked"
        );

        fs::write(owner.join("models.json"), "{\"providers\":{}}").unwrap();
        assemble(&owner, &exec, &plan(true)).unwrap();
        let path = exec.agent_dir.join("models.json");
        assert!(path.is_symlink());
        assert_eq!(fs::read_link(&path).unwrap(), owner.join("models.json"));
    }

    #[test]
    fn auth_is_linked_only_when_owner_file_exists() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        fs::remove_file(owner.join("auth.json")).unwrap();
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();
        assert!(!exec.agent_dir.join("auth.json").exists());
        assert!(fs::symlink_metadata(exec.agent_dir.join("auth.json")).is_err());

        fs::write(owner.join("auth.json"), "{}").unwrap();
        assemble(&owner, &exec, &plan(true)).unwrap();
        assert!(exec.agent_dir.join("auth.json").is_symlink());
    }

    #[test]
    fn settings_keep_only_allowlisted_keys_and_never_model_defaults() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        fs::write(
            owner.join("settings.json"),
            json!({
                "steeringMode": "all",
                "defaultProvider": "owner-provider",
                "defaultModel": "owner-model",
                "defaultThinkingLevel": "high",
                "modelThinkingLevels": {"p/m": "low"},
                "thinkingBudgets": {"low": 1},
                "enabledModels": ["p/*"],
                "hideThinkingBlock": true,
                "unknownKey": true,
                "compaction": {
                    "enabled": false,
                    "keepRecentTokens": 1,
                    "modelOverrides": {"p/m": {"reserveTokens": 2}},
                    "unknown": true,
                },
            })
            .to_string(),
        )
        .unwrap();
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();
        let text = fs::read_to_string(exec.agent_dir.join("settings.json")).unwrap();
        let settings: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(settings["steeringMode"], "all");
        assert_eq!(settings["compaction"]["enabled"], false);
        assert_eq!(settings["compaction"]["keepRecentTokens"], 1);
        for dropped in [
            "defaultProvider",
            "defaultModel",
            "defaultThinkingLevel",
            "modelThinkingLevels",
            "thinkingBudgets",
            "enabledModels",
            "hideThinkingBlock",
            "unknownKey",
        ] {
            assert!(settings.get(dropped).is_none(), "{dropped} kept: {text}");
        }
        assert!(settings["compaction"].get("modelOverrides").is_none());
        assert!(settings["compaction"].get("unknown").is_none());
    }

    #[test]
    fn agent_dir_without_owner_dir_is_assembled_without_links() {
        let root = TempDir::new().unwrap();
        let owner = root.path().join("absent");
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();
        for name in MANAGED.iter().filter(|name| **name != "settings.json") {
            let path = exec.agent_dir.join(name);
            assert!(
                fs::symlink_metadata(&path).is_err(),
                "unexpected {name} without an owner dir"
            );
        }
        let settings: Value =
            serde_json::from_slice(&fs::read(exec.agent_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings, json!({}));
    }

    type Snapshot = BTreeMap<PathBuf, (Option<SystemTime>, u64)>;

    fn snapshot(root: &Path) -> Snapshot {
        fn walk(root: &Path, dir: &Path, out: &mut Snapshot) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let meta = fs::symlink_metadata(&path).unwrap();
                out.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    (meta.modified().ok(), meta.len()),
                );
                if meta.is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn owner_dir_is_never_written() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        let before = snapshot(&owner);
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(true)).unwrap();
        assemble(&owner, &exec, &plan(false)).unwrap();
        assert_eq!(snapshot(&owner), before);
    }

    #[test]
    fn trust_linked_only_for_owner_trust() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        let exec = layout(root.path(), "exec");
        assemble(&owner, &exec, &plan(false)).unwrap();
        assert!(fs::symlink_metadata(exec.agent_dir.join("trust.json")).is_err());

        assemble(&owner, &exec, &plan(true)).unwrap();
        assert!(exec.agent_dir.join("trust.json").is_symlink());
    }

    #[test]
    fn clean_and_preset_leave_no_context_file_in_the_agent_dir() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        let exec = layout(root.path(), "exec");
        let mut plan = plan(true);
        plan.instructions.mode = InstructionMode::Preset;
        plan.instructions.text = "PRESET_CANARY".into();
        assemble(&owner, &exec, &plan).unwrap();
        assert!(
            fs::symlink_metadata(exec.agent_dir.join("AGENTS.md")).is_err(),
            "the preset must travel through --append-system-prompt"
        );

        plan.instructions.mode = InstructionMode::Clean;
        assemble(&owner, &exec, &plan).unwrap();
        assert!(
            fs::symlink_metadata(exec.agent_dir.join("AGENTS.md")).is_err(),
            "clean must not link the owner's context file"
        );
    }

    #[test]
    fn two_executions_have_disjoint_dirs() {
        let root = TempDir::new().unwrap();
        let owner = owner_dir(root.path());
        let first = layout(root.path(), "exec-a");
        let second = layout(root.path(), "exec-b");
        assemble(&owner, &first, &plan(true)).unwrap();
        assemble(&owner, &second, &plan(true)).unwrap();

        assert_ne!(first.agent_dir, second.agent_dir);
        assert_ne!(
            session_root(root.path(), "conversation-a"),
            session_root(root.path(), "conversation-b")
        );
        // Общий только логин: обе ссылки ведут в один файл владельца.
        assert_eq!(
            fs::read_link(first.agent_dir.join("auth.json")).unwrap(),
            fs::read_link(second.agent_dir.join("auth.json")).unwrap()
        );
        fs::write(
            first.agent_dir.join("settings.json"),
            "{\"steeringMode\":\"one-at-a-time\"}",
        )
        .unwrap();
        let second_settings = fs::read_to_string(second.agent_dir.join("settings.json")).unwrap();
        assert!(second_settings.contains("\"all\""));
    }
}
