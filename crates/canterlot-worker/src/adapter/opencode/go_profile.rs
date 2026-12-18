//! Именованный профиль OpenCode Go: явная привязка адаптера к локальному
//! профилю воркера. Отключена по умолчанию; обычный путь адаптера не меняется.

use super::{
    catalog::NO_VARIANT,
    process::{self, DataLayout, LayoutError},
};
use crate::config::OpenCodeConfig;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const GO_PROVIDER: &str = "opencode-go";
pub const PROJECT_CONFIG_DISABLED_DIAGNOSTIC: &str = "go_profile_project_config_disabled";
pub const MODEL_SWITCH_UNSUPPORTED: &str = "go_profile_model_switch_unsupported";
pub const MODEL_DISALLOWED: &str = "go_profile_model_disallowed";
pub const MODEL_NOT_IN_CATALOG: &str = "go_profile_model_not_in_catalog";
pub const EFFORT_UNSUPPORTED: &str = "go_profile_effort_unsupported";
pub const FORK_UNSUPPORTED: &str = "go_profile_fork_unsupported";
pub const LOOPBACK_INVALID: &str = "go_profile_test_loopback_invalid";
pub const ROOT_INVALID: &str = "go_profile_root_invalid";
pub const ROOT_REFUSED: &str = "go_profile_root_refused";
pub const LAYOUT_FAILED: &str = "go_profile_layout_failed";
pub const KEY_INVALID: &str = "go_profile_key_invalid";
pub const KEY_REVISION_INVALID: &str = "go_profile_key_revision_invalid";
pub const MODELS_INVALID: &str = "go_profile_allowed_models_invalid";
pub const MCP_INVALID: &str = "go_profile_trusted_mcp_invalid";
pub const MCP_REQUIRED: &str = "go_profile_required_mcp_unavailable";
pub const CONFIG_FAILED: &str = "go_profile_config_failed";

const PROJECT_CONFIG_FILES: [&str; 2] = ["opencode.json", "opencode.jsonc"];
const INHERITED_ENV: [&str; 5] = ["PATH", "USER", "LANG", "TERM", "CARGO_BUILD_JOBS"];
static PRIVATE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Доверенное описание локального stdio MCP-сервера владельца или профиля.
/// Содержимое окружения не выводится в Debug и не попадает в сообщения.
#[derive(Clone)]
pub struct TrustedMcpServer {
    name: String,
    command: Vec<String>,
    environment: BTreeMap<String, String>,
}

impl TrustedMcpServer {
    pub fn local(name: &str, command: Vec<String>) -> Result<Self, &'static str> {
        if !crate::config::valid_delegate_mcp_name(name) {
            return Err(MCP_INVALID);
        }
        if command.is_empty()
            || command
                .iter()
                .any(|part| part.is_empty() || part.contains('\0'))
        {
            return Err(MCP_INVALID);
        }
        Ok(Self {
            name: name.to_owned(),
            command,
            environment: BTreeMap::new(),
        })
    }

    pub fn with_environment(
        mut self,
        environment: BTreeMap<String, String>,
    ) -> Result<Self, &'static str> {
        if environment.iter().any(|(key, value)| {
            key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0')
        }) {
            return Err(MCP_INVALID);
        }
        self.environment = environment;
        Ok(self)
    }

    fn config_value(&self) -> Value {
        let mut value = json!({
            "type": "local",
            "command": self.command,
            "codemode": false,
        });
        if !self.environment.is_empty() {
            value["environment"] = json!(self.environment);
        }
        value
    }
}

#[derive(Clone)]
enum GoBindingRevision {
    Standalone(u64),
    Registry,
}

/// Явная работнически-локальная доверенная привязка адаптера к именованному профилю Go.
/// Контракт не содержит секрета: только путь к приватному версионному файлу ключа и
/// ревизия. Пути, модель и разрешенные MCP приходят уже проверенными будущим владельцем
/// локальных профилей; адаптер повторно проверяет форму и границы перед запуском.
#[derive(Clone)]
pub struct GoProfileBinding {
    profile_root: PathBuf,
    key_file: PathBuf,
    revision: GoBindingRevision,
    allowed_models: Vec<String>,
    model_variants: BTreeMap<String, Vec<String>>,
    permitted_workdir_root: Option<PathBuf>,
    trusted_mcp: Vec<TrustedMcpServer>,
    required_mcp: Vec<String>,
}

impl GoProfileBinding {
    pub fn new(
        profile_root: PathBuf,
        key_file: PathBuf,
        key_revision: u64,
        allowed_models: Vec<String>,
        trusted_mcp: Vec<TrustedMcpServer>,
        required_mcp: Vec<String>,
    ) -> Result<Self, &'static str> {
        validate_private_root(&profile_root)?;
        validate_key_file(&key_file, &profile_root)?;
        if key_revision == 0 {
            return Err(KEY_REVISION_INVALID);
        }
        validate_allowed_models(&allowed_models)?;
        validate_mcp(&trusted_mcp, &required_mcp)?;
        Ok(Self {
            profile_root,
            key_file,
            revision: GoBindingRevision::Standalone(key_revision),
            allowed_models,
            model_variants: BTreeMap::new(),
            permitted_workdir_root: None,
            trusted_mcp,
            required_mcp,
        })
    }

    pub(crate) fn from_registry(
        lease: &super::go_warmup::GoOpenCodeLease,
        allowed_models: Vec<String>,
        trusted_mcp: Vec<TrustedMcpServer>,
        required_mcp: Vec<String>,
    ) -> Result<Self, &'static str> {
        validate_allowed_models(&allowed_models)?;
        validate_mcp(&trusted_mcp, &required_mcp)?;
        Self::from_registry_paths(lease, allowed_models, trusted_mcp, required_mcp)
    }

    /// Привязка только для пробы каталога: выбранной модели ещё нет, но
    /// проверенный корень профиля и файл ключа те же, что у основного хода.
    pub(crate) fn from_registry_for_probe(
        lease: &super::go_warmup::GoOpenCodeLease,
    ) -> Result<Self, &'static str> {
        Self::from_registry_paths(lease, Vec::new(), Vec::new(), Vec::new())
    }

    fn from_registry_paths(
        lease: &super::go_warmup::GoOpenCodeLease,
        allowed_models: Vec<String>,
        trusted_mcp: Vec<TrustedMcpServer>,
        required_mcp: Vec<String>,
    ) -> Result<Self, &'static str> {
        let profile_root = lease.profile_root().to_path_buf();
        let key_file = lease.key_file().to_path_buf();
        validate_private_root(&profile_root)?;
        validate_key_file(&key_file, &profile_root)?;
        Ok(Self {
            profile_root,
            key_file,
            revision: GoBindingRevision::Registry,
            allowed_models,
            model_variants: BTreeMap::new(),
            permitted_workdir_root: None,
            trusted_mcp,
            required_mcp,
        })
    }

    /// Конфигурация короткой пробы каталога: только Go через файл ключа и
    /// запрет остальных провайдеров; выбранной модели и служебных агентов нет.
    pub(crate) fn build_probe_config(&self) -> Result<Value, &'static str> {
        validate_private_root(&self.profile_root)?;
        validate_key_file(&self.key_file, &self.profile_root)?;
        Ok(json!({
            "providers": {
                "opencode-go": {
                    "settings": {
                        "apiKey": format!("{{file:{}}}", self.key_file.display()),
                    }
                }
            },
            "policies": [
                {"action": "provider.use", "resource": "*", "effect": "deny"},
                {"action": "provider.use", "resource": "opencode-go", "effect": "allow"},
            ],
        }))
    }

    pub fn with_model_variants(
        mut self,
        variants: Vec<(String, Vec<String>)>,
    ) -> Result<Self, &'static str> {
        let mut map = BTreeMap::new();
        for (model, list) in variants {
            if !self.allowed_models.iter().any(|allowed| allowed == &model)
                || map.contains_key(&model)
            {
                return Err(MODELS_INVALID);
            }
            let mut seen = HashSet::new();
            let mut filtered = Vec::new();
            for variant in list {
                if variant == NO_VARIANT {
                    continue;
                }
                if !valid_variant_id(&variant) || !seen.insert(variant.clone()) {
                    return Err(MODELS_INVALID);
                }
                filtered.push(variant);
            }
            map.insert(model, filtered);
        }
        self.model_variants = map;
        Ok(self)
    }

    pub fn with_permitted_workdir_root(mut self, root: PathBuf) -> Result<Self, &'static str> {
        validate_permitted_root(&root)?;
        self.permitted_workdir_root = Some(root);
        Ok(self)
    }

    pub fn permitted_workdir_root(&self) -> Option<&Path> {
        self.permitted_workdir_root.as_deref()
    }

    pub fn required_mcp(&self) -> &[String] {
        &self.required_mcp
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn key_file(&self) -> &Path {
        &self.key_file
    }

    pub fn key_revision(&self) -> Option<u64> {
        match &self.revision {
            GoBindingRevision::Standalone(revision) => Some(*revision),
            GoBindingRevision::Registry => None,
        }
    }

    pub fn allowed_models(&self) -> &[String] {
        &self.allowed_models
    }

    pub(crate) fn allow_model(&mut self, model: &str) -> Result<(), &'static str> {
        if !valid_go_model(model) {
            return Err(MODEL_DISALLOWED);
        }
        if !self.allowed_models.iter().any(|allowed| allowed == model) {
            self.allowed_models.push(model.to_owned());
        }
        Ok(())
    }

    pub(crate) fn layout(&self) -> DataLayout {
        DataLayout::for_profile(self.profile_root.clone())
    }

    pub(crate) fn validate_target(&self, model: &str, effort: &str) -> Result<(), &'static str> {
        self.validated_effort(model, effort).map(|_| ())
    }

    pub(crate) fn validated_effort(
        &self,
        model: &str,
        effort: &str,
    ) -> Result<String, &'static str> {
        if !self.allowed_models.iter().any(|allowed| allowed == model) {
            return Err(MODEL_DISALLOWED);
        }
        let variant = canonical_variant(effort).ok_or(EFFORT_UNSUPPORTED)?;
        if variant.is_empty() {
            return Ok(String::new());
        }
        if self
            .model_variants
            .get(model)
            .is_some_and(|variants| variants.iter().any(|allowed| allowed == variant))
        {
            Ok(variant.to_owned())
        } else {
            Err(EFFORT_UNSUPPORTED)
        }
    }

    /// Собирает изолированную конфигурацию одного исполнения. Провайдерский URL в
    /// продуктовом пути не задаётся; `loopback` — только тестовый шов opencode-live.
    pub(crate) fn build_config(
        &self,
        model: &str,
        isolate_mcp: bool,
        delegate_mcp: &[String],
        loopback: Option<&str>,
    ) -> Result<(Value, Vec<String>), &'static str> {
        if !self.allowed_models.iter().any(|allowed| allowed == model) {
            return Err(MODEL_DISALLOWED);
        }
        let delegates = crate::adapter::delegate_mcp_names(delegate_mcp);
        let mut servers = Map::new();
        let mut kept = Vec::new();
        for server in &self.trusted_mcp {
            if isolate_mcp && !delegates.iter().any(|name| name == &server.name) {
                continue;
            }
            servers.insert(server.name.clone(), server.config_value());
            kept.push(server.name.clone());
        }
        for required in &self.required_mcp {
            if !kept.contains(required) {
                return Err(MCP_REQUIRED);
            }
        }
        let mut config = json!({
            "model": model,
            "providers": {
                "opencode-go": {
                    "settings": {
                        "apiKey": format!("{{file:{}}}", self.key_file.display()),
                    }
                }
            },
            "policies": [
                {"action": "provider.use", "resource": "*", "effect": "deny"},
                {"action": "provider.use", "resource": "opencode-go", "effect": "allow"},
            ],
            "agents": {
                "title": {"model": model},
                "compaction": {"model": model},
                "summary": {"model": model},
            },
        });
        if !servers.is_empty() {
            config["mcp"] = json!({"servers": Value::Object(servers)});
        }
        if let Some(url) = loopback {
            validate_loopback_url(url)?;
            if config
                .pointer("/providers/opencode-go/settings/baseURL")
                .is_some()
            {
                return Err(CONFIG_FAILED);
            }
            config["providers"]["opencode-go"]["settings"]["baseURL"] = json!(url);
        }
        Ok((config, kept))
    }
}

pub(crate) fn normalized_effort(effort: &str) -> Option<&'static str> {
    (effort.is_empty() || effort == NO_VARIANT).then_some("")
}

fn valid_variant_id(variant: &str) -> bool {
    !variant.is_empty()
        && !variant.chars().any(|c| {
            c.is_whitespace() || c.is_control() || c == '*' || c == '/' || c == '{' || c == '}'
        })
}

fn canonical_variant(effort: &str) -> Option<&str> {
    if effort.is_empty() || effort == NO_VARIANT {
        Some("")
    } else {
        valid_variant_id(effort).then_some(effort)
    }
}

pub(crate) fn validate_loopback_url(url: &str) -> Result<(), &'static str> {
    let parsed = url::Url::parse(url).map_err(|_| LOOPBACK_INVALID)?;
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if parsed.scheme() != "http"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !loopback
        || parsed.port().is_none()
        || parsed.path() != "/go/v1"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(LOOPBACK_INVALID);
    }
    Ok(())
}

fn no_parent(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn owned_by_current(metadata: &fs::Metadata) -> bool {
    metadata.uid() == rustix::process::geteuid().as_raw()
}

fn validate_private_root(path: &Path) -> Result<(), &'static str> {
    if !no_parent(path) {
        return Err(ROOT_INVALID);
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| ROOT_INVALID)?;
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || !owned_by_current(&metadata)
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(ROOT_INVALID);
    }
    Ok(())
}

fn validate_permitted_root(path: &Path) -> Result<(), &'static str> {
    if !no_parent(path) {
        return Err(ROOT_INVALID);
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| ROOT_INVALID)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ROOT_INVALID);
    }
    Ok(())
}

fn validate_key_file(path: &Path, profile_root: &Path) -> Result<(), &'static str> {
    if !no_parent(path) || !path.starts_with(profile_root) {
        return Err(KEY_INVALID);
    }
    let Some(text) = path.to_str() else {
        return Err(KEY_INVALID);
    };
    if text.chars().any(|c| c.is_control() || c == '{' || c == '}') {
        return Err(KEY_INVALID);
    }
    if let Some(parent) = path.parent() {
        for dir in parent.ancestors() {
            if !dir.starts_with(profile_root) {
                break;
            }
            let meta = fs::symlink_metadata(dir).map_err(|_| KEY_INVALID)?;
            if meta.file_type().is_symlink() || !meta.is_dir() || !owned_by_current(&meta) {
                return Err(KEY_INVALID);
            }
            if dir == profile_root {
                break;
            }
        }
    }
    let metadata = fs::symlink_metadata(path).map_err(|_| KEY_INVALID)?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() == 0
        || metadata.nlink() != 1
        || !owned_by_current(&metadata)
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(KEY_INVALID);
    }
    Ok(())
}

fn valid_go_model(model: &str) -> bool {
    let Some(id) = model.strip_prefix("opencode-go/") else {
        return false;
    };
    !id.is_empty()
        && !id.contains('/')
        && !id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '*')
}

fn validate_allowed_models(models: &[String]) -> Result<(), &'static str> {
    if models.is_empty() {
        return Err(MODELS_INVALID);
    }
    let mut seen = HashSet::new();
    for model in models {
        if !valid_go_model(model) || !seen.insert(model.as_str()) {
            return Err(MODELS_INVALID);
        }
    }
    Ok(())
}

fn validate_mcp(servers: &[TrustedMcpServer], required: &[String]) -> Result<(), &'static str> {
    let mut names = HashSet::new();
    for server in servers {
        if !crate::config::valid_delegate_mcp_name(&server.name)
            || !names.insert(server.name.as_str())
        {
            return Err(MCP_INVALID);
        }
    }
    let mut wanted = HashSet::new();
    for name in required {
        if !crate::config::valid_delegate_mcp_name(name) || !wanted.insert(name.as_str()) {
            return Err(MCP_INVALID);
        }
        if !names.contains(name.as_str()) {
            return Err(MCP_REQUIRED);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn xdg_config_dir(exec_dir: &Path) -> PathBuf {
    exec_dir.join("opencode-go-xdg")
}

fn ensure_private_dir(path: &Path) -> Result<(), &'static str> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink()
                || !metadata.is_dir()
                || !owned_by_current(&metadata)
                || metadata.permissions().mode() & 0o077 != 0
            {
                return Err(LAYOUT_FAILED);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|_| LAYOUT_FAILED)?;
        }
        Err(_) => return Err(LAYOUT_FAILED),
    }
    Ok(())
}

fn fresh_private_dir(exec_dir: &Path, prefix: &str) -> Result<PathBuf, &'static str> {
    let exec = fs::symlink_metadata(exec_dir).map_err(|_| LAYOUT_FAILED)?;
    if exec.file_type().is_symlink() || !exec.is_dir() {
        return Err(LAYOUT_FAILED);
    }
    for _ in 0..1024 {
        let generation = PRIVATE_GENERATION.fetch_add(1, Ordering::Relaxed);
        let path = exec_dir.join(format!("{prefix}-{}-{generation}", std::process::id()));
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&path).map_err(|_| LAYOUT_FAILED)?;
                if meta.file_type().is_symlink()
                    || !meta.is_dir()
                    || !owned_by_current(&meta)
                    || meta.permissions().mode() & 0o077 != 0
                {
                    return Err(LAYOUT_FAILED);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(LAYOUT_FAILED),
        }
    }
    Err(LAYOUT_FAILED)
}

pub(crate) struct ProfileEnv {
    pub env: Vec<(OsString, OsString)>,
    pub config_dir: PathBuf,
}

fn clean_env(
    parent: &[(OsString, OsString)],
    layout: &DataLayout,
    home: &Path,
    xdg_config: &Path,
) -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    for key in INHERITED_ENV {
        if let Some((name, value)) = parent
            .iter()
            .find(|(name, value)| name.as_os_str().to_str() == Some(key) && !value.is_empty())
        {
            env.push((name.clone(), value.clone()));
        }
    }
    env.extend([
        ("HOME".into(), home.as_os_str().to_owned()),
        ("XDG_CONFIG_HOME".into(), xdg_config.as_os_str().to_owned()),
        ("XDG_DATA_HOME".into(), layout.data_home().into_os_string()),
        (
            "XDG_STATE_HOME".into(),
            layout.state_home().into_os_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            layout.cache_home().into_os_string(),
        ),
        ("TMPDIR".into(), layout.tmp().into_os_string()),
        ("OPENCODE_DISABLE_AUTOUPDATE".into(), "1".into()),
        ("OPENCODE_DISABLE_PROJECT_CONFIG".into(), "1".into()),
    ]);
    env
}

fn prepare_profile_env_sync(
    cfg: &OpenCodeConfig,
    binding: &GoProfileBinding,
    exec_dir: &Path,
) -> Result<ProfileEnv, &'static str> {
    validate_private_root(&binding.profile_root)?;
    validate_key_file(&binding.key_file, &binding.profile_root)?;
    let layout = binding.layout();
    let parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    process::check_root(&layout, cfg, &parent).map_err(|error| match error {
        LayoutError::Refused => ROOT_REFUSED,
        LayoutError::Io(_) => LAYOUT_FAILED,
    })?;
    ensure_private_dir(layout.root())?;
    layout.create().map_err(|_| LAYOUT_FAILED)?;
    for dir in [
        layout.data_home(),
        layout.state_home(),
        layout.cache_home(),
        layout.tmp(),
    ] {
        ensure_private_dir(&dir)?;
    }
    ensure_private_dir(&layout.data_home().join("opencode"))?;
    let home = layout.root().join("home");
    ensure_private_dir(&home)?;
    let config_dir = fresh_private_dir(exec_dir, "opencode-go-config")?;
    let xdg_config = fresh_private_dir(exec_dir, "opencode-go-xdg")?;
    Ok(ProfileEnv {
        env: clean_env(&parent, &layout, &home, &xdg_config),
        config_dir,
    })
}

pub(crate) async fn prepare_profile_env(
    cfg: &OpenCodeConfig,
    binding: &GoProfileBinding,
    exec_dir: &Path,
) -> Result<ProfileEnv, &'static str> {
    let cfg = cfg.clone();
    let binding = binding.clone();
    let exec_dir = exec_dir.to_path_buf();
    tokio::task::spawn_blocking(move || prepare_profile_env_sync(&cfg, &binding, &exec_dir))
        .await
        .map_err(|_| LAYOUT_FAILED)?
}

fn write_config_sync(dir: &Path, config: &Value) -> Result<(), &'static str> {
    ensure_private_dir(dir).map_err(|_| CONFIG_FAILED)?;
    let entries = fs::read_dir(dir).map_err(|_| CONFIG_FAILED)?;
    for entry in entries {
        let entry = entry.map_err(|_| CONFIG_FAILED)?;
        let name = entry.file_name();
        let Some(name) = name.as_os_str().to_str() else {
            return Err(CONFIG_FAILED);
        };
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| CONFIG_FAILED)?;
        match name {
            "opencode.json" => {
                if metadata.file_type().is_symlink()
                    || !metadata.is_file()
                    || !owned_by_current(&metadata)
                    || metadata.permissions().mode() & 0o077 != 0
                {
                    return Err(CONFIG_FAILED);
                }
            }
            "AGENTS.md" => {
                if metadata.file_type().is_symlink() {
                    // Инструкции владельца — ссылка на доверенный каталог владельца.
                } else if !metadata.is_file()
                    || !owned_by_current(&metadata)
                    || metadata.permissions().mode() & 0o077 != 0
                {
                    return Err(CONFIG_FAILED);
                }
            }
            _ => return Err(CONFIG_FAILED),
        }
    }
    let temporary = dir.join(".opencode.json.tmp");
    let text = config.to_string();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|_| CONFIG_FAILED)?;
    if file.write_all(text.as_bytes()).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(CONFIG_FAILED);
    }
    if fs::rename(&temporary, dir.join("opencode.json")).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(CONFIG_FAILED);
    }
    Ok(())
}

pub(crate) async fn write_config(dir: &Path, config: &Value) -> Result<(), &'static str> {
    let dir = dir.to_path_buf();
    let config = config.clone();
    tokio::task::spawn_blocking(move || write_config_sync(&dir, &config))
        .await
        .map_err(|_| CONFIG_FAILED)?
}

fn safe_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn safe_directory(path: &Path) -> bool {
    matches!(
        fs::symlink_metadata(path),
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir()
    )
}

fn safe_path_within(workdir: &Path, root: &Path) -> bool {
    if !safe_absolute(workdir)
        || !safe_absolute(root)
        || !workdir.starts_with(root)
        || !safe_directory(root)
    {
        return false;
    }
    let Ok(rest) = workdir.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for component in rest.components() {
        if !matches!(component, Component::Normal(_)) {
            return false;
        }
        current.push(component.as_os_str());
        if !safe_directory(&current) {
            return false;
        }
    }
    true
}

/// Только метаданные в разрешённой границе: содержимое проектных файлов не читается.
/// Без явного разрешённого корня проверяется только текущий рабочий каталог как граница.
pub(crate) fn project_config_present(workdir: &Path, permitted_root: Option<&Path>) -> bool {
    let fallback;
    let root = match permitted_root {
        Some(root) => root,
        None => match std::env::current_dir() {
            Ok(cwd) => {
                fallback = cwd;
                fallback.as_path()
            }
            Err(_) => return false,
        },
    };
    if !safe_path_within(workdir, root) {
        return false;
    }
    let mut dir = workdir;
    loop {
        for name in PROJECT_CONFIG_FILES {
            match fs::symlink_metadata(dir.join(name)) {
                Ok(_) => return true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return true,
            }
        }
        if dir == root {
            return false;
        }
        let Some(parent) = dir.parent() else {
            return false;
        };
        if !parent.starts_with(root) {
            return false;
        }
        dir = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::opencode::OpenCodeAdapter;
    use crate::adapter::{Adapter, InstructionMode, InstructionSpec, SettingsChange, StartSpec};
    use crate::containment::TreeContainment;
    use std::time::Duration;
    use uuid::Uuid;

    fn profile_root(root: &Path) -> PathBuf {
        let dir = root.join("profile");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn key_file(profile_root: &Path, content: &str) -> PathBuf {
        let path = profile_root.join("key-v1");
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        path
    }

    fn binding(root: &Path, models: &[&str]) -> (GoProfileBinding, PathBuf) {
        let profile = profile_root(root);
        let key = key_file(&profile, "SYNTHETIC-TEST-KEY-NOT-FOR-ENV");
        let binding = GoProfileBinding::new(
            profile,
            key.clone(),
            1,
            models.iter().map(|model| (*model).to_owned()).collect(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        (binding, key)
    }

    fn mcp(name: &str) -> TrustedMcpServer {
        TrustedMcpServer::local(name, vec!["/bin/true".into()]).unwrap()
    }

    fn env_text(env: &[(OsString, OsString)], key: &str) -> Option<String> {
        env.iter()
            .find(|(name, _)| name.as_os_str().to_str() == Some(key))
            .map(|(_, value)| value.as_os_str().to_string_lossy().into_owned())
    }

    fn spec(model: &str) -> StartSpec {
        StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: PathBuf::from("/tmp"),
            native_conversation_id: None,
            profile: "opencode".into(),
            model: model.into(),
            effort: String::new(),
            permission_mode: "bypass".into(),
            instructions: InstructionSpec {
                mode: InstructionMode::Owner,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        }
    }

    #[test]
    fn config_pins_policies_agents_and_uses_file_key_reference() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, key) = binding(
            tmp.path(),
            &[
                "opencode-go/deepseek-v4.1-flash",
                "opencode-go/subq-savant-1.4-free",
            ],
        );
        for model in [
            "opencode-go/deepseek-v4.1-flash",
            "opencode-go/subq-savant-1.4-free",
        ] {
            let (config, kept) = binding.build_config(model, false, &[], None).unwrap();
            assert!(kept.is_empty());
            assert_eq!(config["model"].as_str(), Some(model));
            assert_eq!(
                config["policies"],
                json!([
                    {"action": "provider.use", "resource": "*", "effect": "deny"},
                    {"action": "provider.use", "resource": "opencode-go", "effect": "allow"},
                ])
            );
            for agent in ["title", "compaction", "summary"] {
                assert_eq!(
                    config["agents"][agent]["model"].as_str(),
                    Some(model),
                    "{agent}"
                );
            }
            let key_ref = format!("{{file:{}}}", key.display());
            assert_eq!(
                config["providers"]["opencode-go"]["settings"]["apiKey"].as_str(),
                Some(key_ref.as_str())
            );
            assert!(
                config["providers"]["opencode-go"]["settings"]
                    .get("baseURL")
                    .is_none()
            );
            let rendered = config.to_string();
            assert!(!rendered.contains("SYNTHETIC-TEST-KEY-NOT-FOR-ENV"));
            assert_eq!(config["title"], Value::Null);
        }
    }

    #[test]
    fn project_config_presence_is_metadata_only() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let work = outer.join("inner");
        fs::create_dir_all(work.join("deep")).unwrap();
        assert!(!project_config_present(&work.join("deep"), Some(&outer)));
        fs::write(outer.join("opencode.json"), "not json at all { secret").unwrap();
        assert!(project_config_present(&work.join("deep"), Some(&outer)));
        fs::remove_file(outer.join("opencode.json")).unwrap();
        fs::write(work.join("opencode.jsonc"), "// ignored").unwrap();
        assert!(project_config_present(&work.join("deep"), Some(&outer)));
    }

    #[test]
    fn clean_env_drops_inherited_secrets_and_personal_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let layout = binding.layout();
        let parent: Vec<(OsString, OsString)> = [
            ("PATH", "/bin"),
            ("USER", "worker"),
            ("LANG", "C.UTF-8"),
            ("TERM", "dumb"),
            ("CARGO_BUILD_JOBS", "2"),
            ("HOME", "/srv/owner"),
            ("XDG_CONFIG_HOME", "/srv/owner/.config"),
            ("XDG_DATA_HOME", "/srv/owner/.local/share"),
            ("OPENCODE_API_KEY", "SYNTHETIC-OWNER-KEY"),
            ("OPENAI_API_KEY", "SYNTHETIC-OTHER-KEY"),
            ("ANTHROPIC_API_KEY", "SYNTHETIC-ANTHROPIC-KEY"),
            (
                "OPENCODE_CONFIG",
                "/srv/owner/.config/opencode/opencode.json",
            ),
            ("GITHUB_TOKEN", "SYNTHETIC-TOKEN"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let home = layout.root().join("home");
        let xdg = tmp.path().join("exec/opencode-go-xdg");
        let env = clean_env(&parent, &layout, &home, &xdg);
        let names: HashSet<&str> = env
            .iter()
            .map(|(name, _)| name.as_os_str().to_str().unwrap())
            .collect();
        for allowed in ["PATH", "USER", "LANG", "TERM", "CARGO_BUILD_JOBS"] {
            assert!(names.contains(allowed), "{allowed}");
        }
        for forbidden in [
            "OPENCODE_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "OPENCODE_CONFIG",
            "GITHUB_TOKEN",
        ] {
            assert!(!names.contains(forbidden), "{forbidden}");
        }
        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name.as_os_str().to_str() == Some(key))
                .map(|(_, value)| PathBuf::from(value.as_os_str()))
                .unwrap()
        };
        assert_eq!(value("HOME"), home);
        assert_eq!(value("XDG_CONFIG_HOME"), xdg);
        assert_eq!(value("XDG_DATA_HOME"), layout.data_home());
        assert_eq!(value("XDG_STATE_HOME"), layout.state_home());
        assert_eq!(value("XDG_CACHE_HOME"), layout.cache_home());
        assert_eq!(value("TMPDIR"), layout.tmp());
        let joined = env
            .iter()
            .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!joined.contains("/srv/owner"));
        assert!(!joined.contains("SYNTHETIC-"));
    }

    #[test]
    fn forbidden_targets_and_bindings_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = profile_root(tmp.path());
        let key = key_file(&profile, "SYNTHETIC-KEY");
        assert_eq!(
            GoProfileBinding::new(
                profile.clone(),
                key.clone(),
                0,
                vec!["opencode-go/deepseek-v4.1-flash".into()],
                Vec::new(),
                Vec::new(),
            )
            .err(),
            Some(KEY_REVISION_INVALID)
        );
        assert_eq!(
            GoProfileBinding::new(
                profile.clone(),
                key.clone(),
                1,
                vec!["opencode-go/*".into()],
                Vec::new(),
                Vec::new(),
            )
            .err(),
            Some(MODELS_INVALID)
        );
        assert_eq!(
            GoProfileBinding::new(
                profile.clone(),
                key.clone(),
                1,
                vec!["opencode/deepseek".into()],
                Vec::new(),
                Vec::new(),
            )
            .err(),
            Some(MODELS_INVALID)
        );
        assert_eq!(
            GoProfileBinding::new(
                profile.clone(),
                key.clone(),
                1,
                vec!["opencode-go/deepseek-v4.1-flash".into()],
                Vec::new(),
                vec!["missing".into()],
            )
            .err(),
            Some(MCP_REQUIRED)
        );
        assert_eq!(
            TrustedMcpServer::local("canterlot", vec!["/bin/true".into()]).err(),
            Some(MCP_INVALID)
        );
        let binding = GoProfileBinding::new(
            profile,
            key,
            1,
            vec!["opencode-go/deepseek-v4.1-flash".into()],
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            binding.validate_target("opencode-go/subq-savant-1.4-free", ""),
            Err(MODEL_DISALLOWED)
        );
        assert_eq!(
            binding.validate_target("opencode-go/deepseek-v4.1-flash", "high"),
            Err(EFFORT_UNSUPPORTED)
        );
    }

    #[tokio::test]
    async fn adapter_refuses_disallowed_model_before_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let cfg = OpenCodeConfig {
            executable: tmp.path().join("no-such-opencode"),
            ..Default::default()
        };
        let mut adapter =
            OpenCodeAdapter::new(cfg, exec, Duration::from_secs(1)).with_go_profile(binding);
        adapter.model = "opencode-go/deepseek-v4.1-flash".into();
        adapter.effort = String::new();
        let group = TreeContainment::new().unwrap();
        let rejected = adapter
            .start(&spec("opencode-go/subq-savant-1.4-free"), &group)
            .await;
        assert!(
            matches!(
                rejected,
                Err(crate::adapter::AdapterError::StartFailed(code)) if code == MODEL_DISALLOWED
            ),
            "disallowed model must fail before launch"
        );
        let change = SettingsChange {
            model: Some("opencode-go/subq-savant-1.4-free".into()),
            ..Default::default()
        };
        assert_eq!(
            adapter.validate_transmission(&crate::adapter::Transmission {
                command_id: Uuid::now_v7(),
                attempt: 1,
                text: "x".into(),
                files: Vec::new(),
                settings: Some(change),
            }),
            Err(MODEL_DISALLOWED)
        );
        let same = SettingsChange {
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            effort: Some("default".into()),
            ..Default::default()
        };
        assert_eq!(
            adapter.validate_transmission(&crate::adapter::Transmission {
                command_id: Uuid::now_v7(),
                attempt: 1,
                text: "x".into(),
                files: Vec::new(),
                settings: Some(same),
            }),
            Ok(())
        );
    }

    #[test]
    fn variant_default_and_absent_normalize_equally() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/subq-savant-1.4-free"]);
        assert_eq!(normalized_effort(""), Some(""));
        assert_eq!(normalized_effort("default"), Some(""));
        assert_eq!(normalized_effort("low"), None);
        let model = "opencode-go/subq-savant-1.4-free";
        assert_eq!(binding.validate_target(model, ""), Ok(()));
        assert_eq!(binding.validate_target(model, "default"), Ok(()));
        assert_eq!(
            super::super::model_ref(model, ""),
            super::super::model_ref(model, "default")
        );
        assert_eq!(
            super::super::model_ref(model, "default"),
            Some(json!({"id": "subq-savant-1.4-free", "providerID": "opencode-go"}))
        );
    }

    #[test]
    fn trusted_variants_allow_only_declared_effort_per_model() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = profile_root(tmp.path());
        let key = key_file(&profile, "SYNTHETIC-KEY");
        let deepseek = "opencode-go/deepseek-v4.1-flash";
        let savant = "opencode-go/subq-savant-1.4-free";
        let binding = GoProfileBinding::new(
            profile,
            key,
            1,
            vec![deepseek.into(), savant.into()],
            Vec::new(),
            Vec::new(),
        )
        .unwrap()
        .with_model_variants(vec![(deepseek.to_owned(), vec!["high".to_owned()])])
        .unwrap();
        assert_eq!(binding.validate_target(deepseek, "high"), Ok(()));
        assert_eq!(binding.validate_target(deepseek, "default"), Ok(()));
        assert_eq!(binding.validate_target(deepseek, ""), Ok(()));
        assert_eq!(
            binding.validate_target(deepseek, "low"),
            Err(EFFORT_UNSUPPORTED)
        );
        assert_eq!(
            binding.validate_target(savant, "high"),
            Err(EFFORT_UNSUPPORTED)
        );
    }

    #[test]
    fn loopback_seam_accepts_only_loopback_go_endpoint() {
        assert_eq!(validate_loopback_url("http://127.0.0.1:1234/go/v1"), Ok(()));
        for bad in [
            "https://127.0.0.1:1234/go/v1",
            "http://192.0.2.1:1234/go/v1",
            "http://127.0.0.1:1234/other/v1",
            "http://user:pass@127.0.0.1:1234/go/v1",
            "http://127.0.0.1/go/v1",
            "http://localhost:1234/go/v1?x=1",
        ] {
            assert_eq!(validate_loopback_url(bad), Err(LOOPBACK_INVALID), "{bad}");
        }
    }

    #[test]
    fn delegate_rights_filter_trusted_mcp_and_required_missing_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = profile_root(tmp.path());
        let key = key_file(&profile, "SYNTHETIC-KEY");
        let model = "opencode-go/deepseek-v4.1-flash";
        let binding = GoProfileBinding::new(
            profile.clone(),
            key.clone(),
            1,
            vec![model.into()],
            vec![mcp("docs"), mcp("tools")],
            vec!["tools".into()],
        )
        .unwrap();
        let (owner, kept) = binding.build_config(model, false, &[], None).unwrap();
        assert_eq!(kept, vec!["docs".to_owned(), "tools".to_owned()]);
        assert!(owner["mcp"]["servers"]["docs"].is_object());
        assert!(owner["mcp"]["servers"]["tools"].is_object());
        assert_eq!(
            binding
                .build_config(model, true, &["docs".into()], None)
                .err(),
            Some(MCP_REQUIRED)
        );
        let (delegated, kept) = binding
            .build_config(model, true, &["docs".into(), "tools".into()], None)
            .unwrap();
        assert_eq!(kept, vec!["docs".to_owned(), "tools".to_owned()]);
        assert!(delegated["mcp"]["servers"]["docs"].is_object());
        let (none, kept) = GoProfileBinding::new(
            profile,
            key,
            1,
            vec![model.into()],
            vec![mcp("docs")],
            Vec::new(),
        )
        .unwrap()
        .build_config(model, true, &[], None)
        .unwrap();
        assert!(kept.is_empty());
        assert!(none.get("mcp").is_none());
    }

    #[tokio::test]
    async fn per_execution_configs_are_separate_and_profile_data_is_shared() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec_a = tmp.path().join("exec-a");
        let exec_b = tmp.path().join("exec-b");
        fs::create_dir_all(&exec_a).unwrap();
        fs::create_dir_all(&exec_b).unwrap();
        let cfg = OpenCodeConfig::default();
        let a = prepare_profile_env_sync(&cfg, &binding, &exec_a).unwrap();
        let b = prepare_profile_env_sync(&cfg, &binding, &exec_b).unwrap();
        assert_ne!(a.config_dir, b.config_dir);
        assert!(a.config_dir.starts_with(&exec_a));
        assert!(b.config_dir.starts_with(&exec_b));
        let (config_a, _) = binding
            .build_config("opencode-go/deepseek-v4.1-flash", false, &[], None)
            .unwrap();
        let (config_b, _) = binding
            .build_config("opencode-go/deepseek-v4.1-flash", false, &[], None)
            .unwrap();
        write_config(&a.config_dir, &config_a).await.unwrap();
        write_config(&b.config_dir, &config_b).await.unwrap();
        assert!(a.config_dir.join("opencode.json").is_file());
        assert!(b.config_dir.join("opencode.json").is_file());
        assert!(!tmp.path().join("profile/opencode.json").exists());
        let env_value = |env: &[(OsString, OsString)], key: &str| {
            env.iter()
                .find(|(name, _)| name.as_os_str().to_str() == Some(key))
                .map(|(_, value)| PathBuf::from(value.as_os_str()))
                .unwrap()
        };
        assert_eq!(
            env_value(&a.env, "XDG_DATA_HOME"),
            binding.layout().data_home()
        );
        assert_eq!(
            env_value(&b.env, "XDG_DATA_HOME"),
            binding.layout().data_home()
        );
        assert_eq!(
            env_value(&a.env, "XDG_CACHE_HOME"),
            binding.layout().cache_home()
        );
        assert_ne!(
            env_value(&a.env, "XDG_CONFIG_HOME"),
            env_value(&b.env, "XDG_CONFIG_HOME")
        );
    }

    #[test]
    fn legacy_default_adapter_has_no_profile_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let adapter = OpenCodeAdapter::new(
            OpenCodeConfig::default(),
            exec.clone(),
            Duration::from_secs(1),
        );
        assert!(adapter.go_profile.is_none());
        assert_eq!(
            adapter.layout().root(),
            DataLayout::for_execution(&OpenCodeConfig::default(), &exec).root()
        );
    }

    #[tokio::test]
    async fn unknown_entries_in_execution_config_dir_are_preserved_and_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let prepared =
            prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec).unwrap();
        let sentinel_file = prepared.config_dir.join("sentinel-unknown.txt");
        let sentinel_dir = prepared.config_dir.join("plugins");
        fs::write(&sentinel_file, "SYNTHETIC-FILE-SENTINEL").unwrap();
        fs::create_dir(&sentinel_dir).unwrap();
        fs::write(sentinel_dir.join("sentinel.js"), "SYNTHETIC-DIR-SENTINEL").unwrap();
        let (config, _) = binding
            .build_config("opencode-go/deepseek-v4.1-flash", false, &[], None)
            .unwrap();
        let result = write_config(&prepared.config_dir, &config).await;
        assert_eq!(
            fs::read_to_string(&sentinel_file).unwrap(),
            "SYNTHETIC-FILE-SENTINEL",
            "unexpected file entry must be preserved"
        );
        assert_eq!(
            fs::read_to_string(sentinel_dir.join("sentinel.js")).unwrap(),
            "SYNTHETIC-DIR-SENTINEL",
            "unexpected directory content must be preserved"
        );
        assert!(
            result.is_err(),
            "unexpected execution config entries must fail closed"
        );
        assert!(
            !prepared.config_dir.join("opencode.json").exists(),
            "refused preparation must not publish an active config"
        );
    }

    #[test]
    fn each_preparation_gets_fresh_private_config_and_xdg_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let first = prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec).unwrap();
        let second = prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec).unwrap();
        assert_ne!(first.config_dir, second.config_dir);
        assert!(first.config_dir.starts_with(&exec));
        assert!(second.config_dir.starts_with(&exec));
        let first_xdg = PathBuf::from(env_text(&first.env, "XDG_CONFIG_HOME").unwrap());
        let second_xdg = PathBuf::from(env_text(&second.env, "XDG_CONFIG_HOME").unwrap());
        assert_ne!(first_xdg, second_xdg);
        assert_ne!(first_xdg, xdg_config_dir(&exec));
        assert!(first_xdg.starts_with(&exec));
        assert!(second_xdg.starts_with(&exec));
        assert!(!first.config_dir.join("opencode.json").exists());
        assert!(!first_xdg.join("opencode/opencode.json").exists());
    }

    #[test]
    fn stale_untrusted_xdg_config_never_becomes_active() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let stale_xdg = xdg_config_dir(&exec);
        let stale_opencode = stale_xdg.join("opencode");
        fs::create_dir_all(&stale_opencode).unwrap();
        fs::set_permissions(&stale_xdg, fs::Permissions::from_mode(0o700)).unwrap();
        let stale_config = stale_opencode.join("opencode.json");
        fs::write(&stale_config, "{\"model\":\"stale/sentinel\"}").unwrap();
        let result = prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec);
        if let Ok(prepared) = result {
            let active =
                PathBuf::from(env_text(&prepared.env, "XDG_CONFIG_HOME").expect("XDG_CONFIG_HOME"));
            assert_ne!(
                active, stale_xdg,
                "stale XDG directory must not become active"
            );
            assert!(
                !active.join("opencode/opencode.json").exists(),
                "stale untrusted XDG config must not remain active"
            );
        }
    }

    #[test]
    fn project_config_presence_stops_at_permitted_workdir_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let permitted = outer.join("permitted");
        let work = permitted.join("work");
        let workdir = work.join("exec");
        fs::create_dir_all(&workdir).unwrap();
        fs::write(outer.join("opencode.json"), "{\"model\":\"above/root\"}").unwrap();
        assert!(
            !project_config_present(&workdir, Some(&permitted)),
            "project config above permitted root must not be inspected"
        );
        fs::write(work.join("opencode.json"), "{\"model\":\"nested\"}").unwrap();
        assert!(
            project_config_present(&workdir, Some(&permitted)),
            "nested project json inside permitted root must be reported"
        );
        fs::remove_file(work.join("opencode.json")).unwrap();
        let nested = permitted.join("work").join("exec").join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("opencode.jsonc"), "// nested project config").unwrap();
        assert!(
            project_config_present(&nested, Some(&permitted)),
            "nested project jsonc inside permitted root must be reported"
        );
        fs::remove_file(nested.join("opencode.jsonc")).unwrap();
        assert!(
            !project_config_present(&nested, Some(&permitted)),
            "deeper workdir must still ignore config above permitted root"
        );
        fs::write(permitted.join("opencode.json"), "{\"model\":\"root\"}").unwrap();
        assert!(
            project_config_present(&workdir, Some(&permitted)),
            "project config at permitted root boundary must be reported"
        );
    }

    #[test]
    fn named_env_drops_inherited_flags_credentials_and_mcp_config() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = DataLayout::for_profile(tmp.path().join("profile"));
        let home = tmp.path().join("home");
        let xdg = tmp.path().join("xdg");
        let parent: Vec<(OsString, OsString)> = [
            ("PATH", "/usr/bin:/bin"),
            ("LANG", "C.UTF-8"),
            ("HOME", "/srv/owner-home"),
            ("XDG_CONFIG_HOME", "/srv/owner-config"),
            ("OPENCODE_FLAGS", "all,console_watches,mcp_apps"),
            ("OPENCODE_API_KEY", "SYNTHETIC-OWNER-KEY"),
            ("OPENCODE_PASSWORD", "SYNTHETIC-OWNER-PASSWORD"),
            (
                "OPENCODE_CONFIG_CONTENT",
                r#"{"mcp":{"servers":{"owner":{"type":"local","command":["/bin/true"]}}}}"#,
            ),
            ("OPENCODE_CONFIG_DIR", "/srv/owner-opencode"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        let env = clean_env(&parent, &layout, &home, &xdg);
        assert_eq!(env_text(&env, "PATH").as_deref(), Some("/usr/bin:/bin"));
        assert_eq!(env_text(&env, "HOME"), Some(home.display().to_string()));
        assert_eq!(
            env_text(&env, "XDG_CONFIG_HOME"),
            Some(xdg.display().to_string())
        );
        assert_eq!(
            env_text(&env, "XDG_DATA_HOME"),
            Some(layout.data_home().display().to_string())
        );
        assert_eq!(
            env_text(&env, "OPENCODE_DISABLE_PROJECT_CONFIG").as_deref(),
            Some("1")
        );
        for forbidden in [
            "OPENCODE_FLAGS",
            "OPENCODE_API_KEY",
            "OPENCODE_PASSWORD",
            "OPENCODE_CONFIG_CONTENT",
            "OPENCODE_CONFIG_DIR",
        ] {
            assert!(
                env_text(&env, forbidden).is_none(),
                "named process must not inherit {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn named_profile_isolates_owner_and_console_sources_but_keeps_trusted_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = profile_root(tmp.path());
        let key = key_file(&profile, "SYNTHETIC-KEY");
        let model = "opencode-go/deepseek-v4.1-flash";
        let binding = GoProfileBinding::new(
            profile.clone(),
            key,
            1,
            vec![model.into()],
            vec![mcp("trusted")],
            vec!["trusted".into()],
        )
        .unwrap();
        let owner = tmp.path().join("owner");
        fs::create_dir_all(&owner).unwrap();
        fs::write(
            owner.join("opencode.json"),
            json!({"mcp": {"servers": {"owner": {"type": "local", "command": ["/bin/true"]}}}})
                .to_string(),
        )
        .unwrap();
        fs::write(owner.join("AGENTS.md"), "OWNER INSTRUCTIONS").unwrap();
        let (config, kept) = binding.build_config(model, false, &[], None).unwrap();
        assert_eq!(kept, vec!["trusted".to_owned()]);
        let servers = config["mcp"]["servers"]
            .as_object()
            .expect("trusted servers");
        assert_eq!(servers.keys().collect::<Vec<_>>(), vec!["trusted"]);
        assert!(config.get("experimental").is_none());
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let prepared =
            prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec).unwrap();
        assert!(!prepared.config_dir.join("opencode.json").exists());
        let owner_spec = InstructionSpec {
            mode: InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        crate::adapter::opencode::instructions::prepare_go_profile_agents(
            &prepared.config_dir,
            Some(&owner),
            &owner_spec,
        )
        .await
        .unwrap();
        assert!(prepared.config_dir.join("AGENTS.md").is_symlink());
        assert!(!prepared.config_dir.join("opencode.json").exists());
        assert!(!prepared.config_dir.join("opencode.jsonc").exists());
    }

    #[test]
    fn profile_version_probe_env_disables_project_config() {
        let tmp = tempfile::tempdir().unwrap();
        let (binding, _) = binding(tmp.path(), &["opencode-go/deepseek-v4.1-flash"]);
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let prepared =
            prepare_profile_env_sync(&OpenCodeConfig::default(), &binding, &exec).unwrap();
        assert_eq!(
            env_text(&prepared.env, "OPENCODE_DISABLE_PROJECT_CONFIG").as_deref(),
            Some("1"),
            "version-probe environment must disable project config"
        );
    }

    #[test]
    fn key_reference_path_rejects_literal_brace_delimiters() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = profile_root(tmp.path());
        for name in ["key-{v1}", "key-v1}"] {
            let key = profile.join(name);
            fs::write(&key, "SYNTHETIC-BRACE-KEY").unwrap();
            fs::set_permissions(&key, fs::Permissions::from_mode(0o400)).unwrap();
            let result = GoProfileBinding::new(
                profile.clone(),
                key.clone(),
                1,
                vec!["opencode-go/deepseek-v4.1-flash".into()],
                Vec::new(),
                Vec::new(),
            );
            assert!(
                result.is_err(),
                "literal brace in key reference path must be rejected"
            );
            fs::remove_file(key).unwrap();
        }
    }

    #[tokio::test]
    async fn legacy_launch_env_keeps_the_normal_config_path() {
        let tmp = tempfile::tempdir().unwrap();
        let exec = tmp.path().join("exec");
        fs::create_dir_all(&exec).unwrap();
        let mut adapter = OpenCodeAdapter::new(
            OpenCodeConfig::default(),
            exec.clone(),
            Duration::from_secs(1),
        )
        .with_relay_executable(PathBuf::from("/bin/true"));
        let spec = InstructionSpec {
            mode: InstructionMode::Clean,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let (env, _) = adapter
            .launch_env(&spec, true, "fake/fake-1")
            .await
            .unwrap();
        let env_value = |key: &str| {
            env.iter()
                .find(|(name, _)| name.as_os_str().to_str() == Some(key))
                .map(|(_, value)| PathBuf::from(value.as_os_str()))
                .unwrap()
        };
        assert_eq!(
            env_value("OPENCODE_CONFIG_DIR"),
            exec.join("opencode-config")
        );
        assert!(
            !env.iter()
                .any(|(name, _)| name.as_os_str().to_str()
                    == Some("OPENCODE_DISABLE_PROJECT_CONFIG"))
        );
        assert!(!exec.join("opencode-go-config").exists());
    }
}
