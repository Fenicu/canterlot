// Рукопожатие и параметры потоков `codex app-server`: initialize, чтение
// конфигурации и аккаунта, developerInstructions и thread/start|resume.
// Ответы config/read и account/read не логируются и не хранятся.
use super::process::LaunchError;
use crate::adapter::{InstructionMode, InstructionSpec};
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Owner,
    Ask,
    Bypass,
    ReadOnly,
}

impl PermissionMode {
    pub fn parse(mode: &str) -> Result<Self, LaunchError> {
        match mode {
            "owner" => Ok(PermissionMode::Owner),
            "ask" => Ok(PermissionMode::Ask),
            "bypass" => Ok(PermissionMode::Bypass),
            "read_only" => Ok(PermissionMode::ReadOnly),
            _ => Err(LaunchError::UnknownPermissionMode),
        }
    }
}

// Действующие значения владельца из config/read; отладка показывает только наличие полей.
// `thread_*` — политика, которую сервер показал при старте треда в режиме владельца:
// запас, когда конфигурация владельца её не задаёт.
pub struct OwnerDefaults {
    pub approval_policy: Option<Value>,
    pub sandbox_mode: Option<String>,
    pub sandbox_workspace_write: Option<Value>,
    pub developer_instructions: Option<String>,
    thread_approval_policy: Option<Value>,
    thread_sandbox: Option<Value>,
}

impl fmt::Debug for OwnerDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerDefaults")
            .field("approval_policy", &self.approval_policy.is_some())
            .field("sandbox_mode", &self.sandbox_mode.is_some())
            .field(
                "sandbox_workspace_write",
                &self.sandbox_workspace_write.is_some(),
            )
            .field(
                "developer_instructions",
                &self.developer_instructions.is_some(),
            )
            .field("thread_policy", &self.thread_approval_policy.is_some())
            .finish()
    }
}

impl OwnerDefaults {
    /// Политика из ответа thread/start, запущенного без полей политики (режим владельца).
    pub fn observe_thread(&mut self, approval: &Value, sandbox: &Value) {
        self.thread_approval_policy = (!approval.is_null()).then(|| approval.clone());
        self.thread_sandbox = (!sandbox.is_null()).then(|| sandbox.clone());
    }

    /// Новое чтение config/read сохраняет наблюдение старта треда.
    pub fn reread(&mut self, result: &Value) {
        let mut next = owner_defaults_from(result);
        next.thread_approval_policy = self.thread_approval_policy.take();
        next.thread_sandbox = self.thread_sandbox.take();
        *self = next;
    }
}

// Ответ config/read — `{config, origins, layers}` (схема ConfigReadResponse).
pub fn owner_defaults_from(result: &Value) -> OwnerDefaults {
    let config = result.get("config").unwrap_or(&Value::Null);
    OwnerDefaults {
        approval_policy: config
            .get("approval_policy")
            .filter(|value| !value.is_null())
            .cloned(),
        sandbox_mode: config
            .get("sandbox_mode")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sandbox_workspace_write: config
            .get("sandbox_workspace_write")
            .filter(|value| value.is_object())
            .cloned(),
        developer_instructions: config
            .get("developer_instructions")
            .and_then(Value::as_str)
            .map(str::to_owned),
        thread_approval_policy: None,
        thread_sandbox: None,
    }
}

// Действующие параметры потока из ответа thread/start|resume.
pub struct Effective {
    pub thread_id: String,
    pub model: String,
    pub approval_policy: Value,
    pub sandbox: Value,
    pub instruction_sources: usize,
    pub cli_version: String,
    /// Каталог из ответа сервера, если он его назвал; расхождение верхнего
    /// уровня и треда читается как отсутствие, а не как выбор одного.
    pub cwd: Option<String>,
    /// Родной путь рулона из ответа `thread/start|resume`, если сервер его назвал.
    pub rollout_path: Option<PathBuf>,
    /// Родословная форка из ответа треда; обычный корень её не имеет.
    pub forked_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    AuthRequired,
    ResumeFailed,
    Protocol,
}

impl StartError {
    pub fn reason(&self) -> &'static str {
        match self {
            StartError::AuthRequired => "auth_required",
            StartError::ResumeFailed => "resume_failed",
            StartError::Protocol => "protocol",
        }
    }
}

pub fn probe_initialize_params(worker_version: &str) -> Value {
    serde_json::json!({
        "clientInfo": {"name": "canterlot", "title": "canterlot", "version": worker_version},
        "capabilities": {"experimentalApi": false},
    })
}

pub fn initialize_params(worker_version: &str) -> Value {
    serde_json::json!({
        "clientInfo": {"name": "canterlot", "title": "canterlot", "version": worker_version},
        "capabilities": {
            "experimentalApi": true,
            "requestAttestation": false,
            "optOutNotificationMethods": [
                "turn/moderationMetadata",
                "remoteControl/status/changed",
                "thread/readState/changed",
                "turn/diff/updated",
            ],
        },
    })
}

pub fn account_read_params() -> Value {
    // Без обновления токена: платного запроса нет.
    serde_json::json!({"refreshToken": false})
}

pub fn config_read_params(cwd: &Path) -> Value {
    serde_json::json!({"cwd": cwd.to_string_lossy(), "includeLayers": false})
}

// Нет аккаунта — запуск невозможен, владелец должен войти сам.
pub fn check_account(result: &Value) -> Result<(), StartError> {
    if result.get("account").is_some_and(|a| !a.is_null()) {
        Ok(())
    } else {
        Err(StartError::AuthRequired)
    }
}

/// Примечание о смене пресета в начале developerInstructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeNote<'a> {
    /// Смены нет (первый запуск).
    None,
    /// Новый пресет: название и версия.
    To { title: &'a str, revision: u64 },
    /// Возврат к «Без инструкций».
    ToClean,
    /// Переход на «Как у владельца».
    ToOwner,
}

/// Примечание о переходе треда на эти инструкции.
pub fn change_note(spec: &InstructionSpec) -> ChangeNote<'_> {
    match spec.mode {
        InstructionMode::Preset => ChangeNote::To {
            title: spec.title.as_str(),
            revision: spec.revision,
        },
        InstructionMode::Clean => ChangeNote::ToClean,
        InstructionMode::Owner => ChangeNote::ToOwner,
    }
}

/// Текст инструкций по режиму пресета: владелец хранит свой текст и блок сервера,
/// «Без инструкций» — пусто (перекрывает owner developer_instructions из конфига),
/// пресет — его текст. Примечание о смене идёт первой строкой. Подсказка DIL
/// (`dil_hint`, только обычные разговоры владельца) дописывается один раз
/// после собранного текста; пустой «Без инструкций» с подсказкой её и несёт.
pub fn compose_developer_instructions(
    spec: &InstructionSpec,
    owner: &OwnerDefaults,
    server_block: &str,
    note: ChangeNote<'_>,
    dil_hint: bool,
) -> String {
    compose_developer_instructions_and_revision(spec, owner, server_block, note, dil_hint, 0).0
}

/// То же, плюс инструкция подсказки следующего сообщения с действующей ревизией.
pub fn compose_developer_instructions_with_inline(
    spec: &InstructionSpec,
    owner: &OwnerDefaults,
    server_block: &str,
    note: ChangeNote<'_>,
    dil_hint: bool,
    inline_revision: u64,
) -> String {
    compose_developer_instructions_and_revision(
        spec,
        owner,
        server_block,
        note,
        dil_hint,
        inline_revision,
    )
    .0
}

/// Собранный текст и ревизия, которая в него действительно вошла: пустая строка без
/// ревизии и ноль, когда инструкции нет. Вызывающий подтверждает именно второе значение.
pub fn compose_developer_instructions_and_revision(
    spec: &InstructionSpec,
    owner: &OwnerDefaults,
    server_block: &str,
    note: ChangeNote<'_>,
    dil_hint: bool,
    inline_revision: u64,
) -> (String, u64) {
    // Текст пресета — данные сообщения: в логи и Debug не попадает.
    let mut body = match spec.mode {
        InstructionMode::Owner => match owner.developer_instructions.as_deref() {
            Some(text) if !text.is_empty() => format!("{text}\n\n{server_block}"),
            _ => server_block.to_owned(),
        },
        // Пусто перекрывает owner developer_instructions из связанного конфига.
        InstructionMode::Clean => String::new(),
        InstructionMode::Preset => spec.text.clone(),
    };
    let prefix = match note {
        ChangeNote::None => None,
        ChangeNote::To { title, revision } => Some(format!(
            "[canterlot] The instructions preset of this conversation changed to «{title}» (revision {revision}); it replaces any earlier canterlot preset instructions in this thread."
        )),
        ChangeNote::ToClean => Some("[canterlot] This conversation no longer uses an instructions preset; disregard earlier canterlot preset instructions in this thread.".to_owned()),
        ChangeNote::ToOwner => Some("[canterlot] This conversation now uses the owner's own configuration; disregard earlier canterlot preset instructions in this thread.".to_owned()),
    };
    if let Some(prefix) = prefix {
        if body.is_empty() {
            body = prefix;
        } else {
            body = format!("{prefix}\n{body}");
        }
    }
    let body = crate::adapter::dil_guidance::append_to(&body, dil_hint);
    let body = crate::adapter::inline_next_guidance::append_to(&body, inline_revision);
    (body, inline_revision)
}

fn thread_policy(mode: PermissionMode) -> (Option<&'static str>, Option<&'static str>) {
    match mode {
        // Везде yolo, кроме чтения: песочница только в read_only. В нём
        // `on-request`: 0.172.0 при `never` молча отказывает, а запрос выхода
        // из песочницы должен дойти до владельца карточкой.
        PermissionMode::Ask => (Some("on-request"), Some("danger-full-access")),
        PermissionMode::Bypass => (Some("never"), Some("danger-full-access")),
        PermissionMode::ReadOnly => (Some("on-request"), Some("read-only")),
        // Владелец: действует его конфигурация, поля опускаем.
        PermissionMode::Owner => (None, None),
    }
}

fn base_params(
    mode: PermissionMode,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
) -> serde_json::Map<String, Value> {
    let mut params = serde_json::Map::new();
    let (approval, sandbox) = thread_policy(mode);
    if let Some(policy) = approval {
        params.insert("approvalPolicy".to_owned(), policy.into());
    }
    params.insert("approvalsReviewer".to_owned(), "user".into());
    params.insert("cwd".to_owned(), workdir.to_string_lossy().into());
    if let Some(sandbox) = sandbox {
        params.insert("sandbox".to_owned(), sandbox.into());
    }
    if let Some(model) = model {
        params.insert("model".to_owned(), model.into());
    }
    params.insert(
        "developerInstructions".to_owned(),
        developer_instructions.into(),
    );
    params
}

pub fn thread_start_params(
    mode: PermissionMode,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
) -> Value {
    thread_start_params_with_dynamic_tools(mode, model, workdir, developer_instructions, None)
}

/// `thread/start` с необязательным списком динамических инструментов. Поле
/// `dynamicTools` есть только у нового `thread/start`: resume/fork его не
/// принимают, поэтому регистрация не повторяется на возобновлении и копии.
pub fn thread_start_params_with_dynamic_tools(
    mode: PermissionMode,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
    dynamic_tools: Option<&Value>,
) -> Value {
    let mut params = base_params(mode, model, workdir, developer_instructions);
    params.insert("ephemeral".to_owned(), false.into());
    params.insert("serviceName".to_owned(), "canterlot".into());
    if let Some(tools) = dynamic_tools {
        params.insert("dynamicTools".to_owned(), tools.clone());
    }
    Value::Object(params)
}

/// Явная политика ветки для `thread/fork`: режим владельца тоже называется значениями,
/// потому что форк иначе унаследовал бы политику источника.
pub fn fork_policy(mode: PermissionMode, owner: &OwnerDefaults) -> (String, String) {
    let (approval, sandbox) = turn_policy(mode, owner);
    let approval = approval
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("on-request")
        .to_owned();
    let sandbox = sandbox
        .as_ref()
        .and_then(sandbox_mode_name)
        .unwrap_or("read-only")
        .to_owned();
    (approval, sandbox)
}

/// Имя режима песочницы `thread/start|fork` по объекту `SandboxPolicy` ответа.
fn sandbox_mode_name(policy: &Value) -> Option<&'static str> {
    match policy.get("type").and_then(Value::as_str) {
        Some("readOnly") => Some("read-only"),
        Some("workspaceWrite") => Some("workspace-write"),
        Some("dangerFullAccess") => Some("danger-full-access"),
        _ => None,
    }
}

/// Совпадает ли действующая песочница ответа с заказанным режимом.
fn sandbox_matches(sandbox: &Value, mode: &str) -> bool {
    sandbox.as_str() == Some(mode) || sandbox_mode_name(sandbox) == Some(mode)
}

/// Параметры `thread/fork` бокового чата. Форма проверена вживую на 0.167.0:
/// `ephemeral: true` с постраничным источником требует `excludeTurns: true`;
/// песочница всегда `read-only`, родительский тред в его ходу не трогается,
/// итог — новый id треда. Модель и инструкции — предназначенные боковому чату.
pub fn thread_fork_params(
    parent_thread_id: &str,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("threadId".to_owned(), parent_thread_id.into());
    params.insert("ephemeral".to_owned(), true.into());
    params.insert("sandbox".to_owned(), "read-only".into());
    params.insert("cwd".to_owned(), workdir.to_string_lossy().into());
    if let Some(model) = model {
        params.insert("model".to_owned(), model.into());
    }
    params.insert(
        "developerInstructions".to_owned(),
        developer_instructions.into(),
    );
    params.insert("excludeTurns".to_owned(), true.into());
    Value::Object(params)
}

/// Параметры `thread/fork` нативной ветки: постоянный форк (не эфемерный помощник
/// бокового чата) с разрезом перед ходом `cut`. Права, песочница, модель и каталог ветки
/// задаются явно, а не наследуются от источника.
pub fn thread_fork_at_params(
    approval: &str,
    sandbox: &str,
    parent_thread_id: &str,
    cut: &str,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("approvalPolicy".to_owned(), approval.into());
    params.insert("approvalsReviewer".to_owned(), "user".into());
    params.insert("cwd".to_owned(), workdir.to_string_lossy().into());
    params.insert("sandbox".to_owned(), sandbox.into());
    if let Some(model) = model {
        params.insert("model".to_owned(), model.into());
    }
    params.insert(
        "developerInstructions".to_owned(),
        developer_instructions.into(),
    );
    params.insert("threadId".to_owned(), parent_thread_id.into());
    params.insert("beforeTurnId".to_owned(), cut.into());
    params.insert("excludeTurns".to_owned(), true.into());
    params.insert("ephemeral".to_owned(), false.into());
    Value::Object(params)
}

/// Поля `workspace-write`, заданные конфигурацией владельца, должны совпасть с ответом:
/// одного имени режима мало, иначе форк с другими `writableRoots` или `networkAccess`
/// выглядел бы тем же, что просили.
pub fn configured_sandbox_matches(sandbox: &Value, owner: &OwnerDefaults) -> bool {
    if sandbox_mode_name(sandbox) != Some("workspace-write") {
        return true;
    }
    let Some(configured) = owner.sandbox_workspace_write.as_ref() else {
        return true;
    };
    [
        ("writable_roots", "writableRoots"),
        ("network_access", "networkAccess"),
        ("exclude_tmpdir_env_var", "excludeTmpdirEnvVar"),
        ("exclude_slash_tmp", "excludeSlashTmp"),
    ]
    .into_iter()
    .all(|(toml, schema)| {
        configured
            .get(toml)
            .is_none_or(|expected| sandbox.get(schema) == Some(expected))
    })
}

/// Ответ форка ветки должен быть тем ребёнком, которого просили. Иначе хаб уже считает
/// ветку нативной, а продолжится чужая сессия или другая политика: отказ до передачи
/// отдаёт ветку тексту.
pub fn verify_branch_fork(
    result: &Value,
    effective: &Effective,
    source: &str,
    workdir: &Path,
    model: Option<&str>,
    approval: &str,
    sandbox: &str,
) -> bool {
    if effective.thread_id == source {
        return false;
    }
    let cwd = result.get("cwd").and_then(Value::as_str);
    if !cwd.is_some_and(|cwd| same_dir(cwd, workdir)) {
        return false;
    }
    if model.is_some_and(|model| effective.model != model) {
        return false;
    }
    effective.approval_policy.as_str() == Some(approval)
        && sandbox_matches(&effective.sandbox, sandbox)
}

fn same_dir(left: &str, right: &Path) -> bool {
    let left = Path::new(left);
    if left == right {
        return true;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

pub fn thread_resume_params(
    thread_id: &str,
    mode: PermissionMode,
    model: Option<&str>,
    workdir: &Path,
    developer_instructions: &str,
) -> Value {
    let mut params = base_params(mode, model, workdir, developer_instructions);
    params.insert("threadId".to_owned(), thread_id.into());
    params.insert("excludeTurns".to_owned(), true.into());
    Value::Object(params)
}

// SandboxPolicy (схема turn/start) из sandbox_mode и [sandbox_workspace_write] конфигурации.
fn sandbox_policy_from_config(mode: &str, write: Option<&Value>) -> Option<Value> {
    match mode {
        "read-only" => Some(serde_json::json!({"type": "readOnly"})),
        "danger-full-access" => Some(serde_json::json!({"type": "dangerFullAccess"})),
        "workspace-write" => {
            let mut policy = serde_json::Map::new();
            policy.insert("type".to_owned(), "workspaceWrite".into());
            for (toml, schema) in [
                ("writable_roots", "writableRoots"),
                ("network_access", "networkAccess"),
                ("exclude_tmpdir_env_var", "excludeTmpdirEnvVar"),
                ("exclude_slash_tmp", "excludeSlashTmp"),
            ] {
                if let Some(value) = write.and_then(|write| write.get(toml)) {
                    policy.insert(schema.to_owned(), value.clone());
                }
            }
            Some(Value::Object(policy))
        }
        _ => None,
    }
}

// Политика для turn/start. Владелец: значения его конфигурации, иначе то, что
// сервер показал при старте треда владельцем, иначе умолчания Codex для
// недоверенного проекта (on-request, только чтение): возврат к «владельцу»
// всегда снимает режим, выбранный раньше.
pub fn turn_policy(mode: PermissionMode, owner: &OwnerDefaults) -> (Option<Value>, Option<Value>) {
    match mode {
        PermissionMode::Ask => (
            Some("on-request".into()),
            Some(serde_json::json!({"type": "dangerFullAccess"})),
        ),
        PermissionMode::Bypass => (
            Some("never".into()),
            Some(serde_json::json!({"type": "dangerFullAccess"})),
        ),
        PermissionMode::ReadOnly => (
            Some("on-request".into()),
            Some(serde_json::json!({"type": "readOnly", "networkAccess": false})),
        ),
        PermissionMode::Owner => {
            let approval = owner
                .approval_policy
                .clone()
                .or_else(|| owner.thread_approval_policy.clone())
                .unwrap_or_else(|| "on-request".into());
            let sandbox = owner
                .sandbox_mode
                .as_deref()
                .and_then(|mode| {
                    sandbox_policy_from_config(mode, owner.sandbox_workspace_write.as_ref())
                })
                .or_else(|| owner.thread_sandbox.clone())
                .unwrap_or_else(|| serde_json::json!({"type": "readOnly", "networkAccess": false}));
            (Some(approval), Some(sandbox))
        }
    }
}

pub fn parse_thread_result(result: &Value) -> Result<Effective, StartError> {
    let thread = result.get("thread").ok_or(StartError::Protocol)?;
    Ok(Effective {
        thread_id: thread
            .get("id")
            .and_then(Value::as_str)
            .ok_or(StartError::Protocol)?
            .to_owned(),
        model: result
            .get("model")
            .and_then(Value::as_str)
            .ok_or(StartError::Protocol)?
            .to_owned(),
        approval_policy: result
            .get("approvalPolicy")
            .cloned()
            .ok_or(StartError::Protocol)?,
        sandbox: result.get("sandbox").cloned().ok_or(StartError::Protocol)?,
        // По схеме поле необязательно (default: []).
        instruction_sources: result
            .get("instructionSources")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        cli_version: thread
            .get("cliVersion")
            .and_then(Value::as_str)
            .ok_or(StartError::Protocol)?
            .to_owned(),
        rollout_path: thread
            .get("path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from),
        forked_from: thread
            .get("forkedFromId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        cwd: {
            let top = result.get("cwd").and_then(Value::as_str);
            let nested = thread.get("cwd").and_then(Value::as_str);
            match (top, nested) {
                (Some(top), Some(nested)) if top == nested => Some(top.to_owned()),
                (Some(top), None) => Some(top.to_owned()),
                (None, Some(nested)) => Some(nested.to_owned()),
                _ => None,
            }
        },
    })
}

#[cfg(test)]
mod fork_at_params_tests {
    use super::*;

    #[test]
    fn owner_markers_do_not_suppress_or_fake_the_inline_next_guidance() {
        let owner = OwnerDefaults {
            approval_policy: None,
            sandbox_mode: None,
            sandbox_workspace_write: None,
            developer_instructions: Some(
                "owner text <<<CANTERLOT-INLINE-NEXT>>> and <<<END-CANTERLOT-INLINE-NEXT>>>".into(),
            ),
            thread_approval_policy: None,
            thread_sandbox: None,
        };
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "preset <<<CANTERLOT-INLINE-NEXT>>> <<<END-CANTERLOT-INLINE-NEXT>>>".into(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let (text, installed) = compose_developer_instructions_and_revision(
            &spec,
            &owner,
            "SERVER_BLOCK",
            ChangeNote::None,
            false,
            5,
        );
        let guidance =
            crate::adapter::inline_next_guidance::INLINE_NEXT_GUIDANCE.trim_end_matches('\n');
        assert_eq!(installed, 5);
        assert_eq!(
            text.matches(guidance).count(),
            1,
            "the composed guidance is present exactly once: {text}"
        );
        let (off, installed_off) = compose_developer_instructions_and_revision(
            &spec,
            &owner,
            "SERVER_BLOCK",
            ChangeNote::None,
            false,
            0,
        );
        assert_eq!(installed_off, 0);
        assert!(!off.contains(guidance), "{off}");
    }

    #[test]
    fn developer_instructions_append_the_inline_next_guidance_after_dil() {
        let owner = OwnerDefaults {
            approval_policy: None,
            sandbox_mode: None,
            sandbox_workspace_write: None,
            developer_instructions: None,
            thread_approval_policy: None,
            thread_sandbox: None,
        };
        let spec = InstructionSpec {
            mode: InstructionMode::Clean,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let both = compose_developer_instructions_with_inline(
            &spec,
            &owner,
            "SERVER_BLOCK",
            ChangeNote::None,
            true,
            5,
        );
        let dil = both.find("<<<CANTERLOT-DIL-GUIDANCE>>>").unwrap();
        let inline = both.find("<<<CANTERLOT-INLINE-NEXT>>>").unwrap();
        assert!(dil < inline, "{both}");
        assert_eq!(
            both.matches("<<<CANTERLOT-INLINE-NEXT>>>").count(),
            1,
            "{both}"
        );
        let off = compose_developer_instructions_with_inline(
            &spec,
            &owner,
            "SERVER_BLOCK",
            ChangeNote::None,
            false,
            0,
        );
        assert!(!off.contains("CANTERLOT-INLINE-NEXT"), "{off}");
        assert!(!off.contains("CANTERLOT-DIL-GUIDANCE"), "{off}");
        assert_eq!(off, "", "«Без инструкций» stays empty without hints");
    }

    #[test]
    fn a_branch_fork_is_persistent_and_carries_the_branch_own_policy() {
        let params = thread_fork_at_params(
            "never",
            "danger-full-access",
            "source-thread",
            "turn-of-N",
            Some("gpt-5.5"),
            Path::new("/srv/branch"),
            "branch instructions",
        );
        assert_eq!(params["threadId"], "source-thread");
        assert_eq!(params["beforeTurnId"], "turn-of-N");
        assert_eq!(params["excludeTurns"], true);
        // Не помощник бокового чата: постоянный тред, а не эфемерный.
        assert_eq!(params["ephemeral"], false);
        assert_eq!(params["cwd"], "/srv/branch");
        assert_eq!(params["model"], "gpt-5.5");
        assert_eq!(params["developerInstructions"], "branch instructions");
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["sandbox"], "danger-full-access");
        let read_only = thread_fork_at_params(
            "on-request",
            "read-only",
            "source-thread",
            "turn-of-N",
            None,
            Path::new("/srv/branch"),
            "",
        );
        assert_eq!(read_only["sandbox"], "read-only");
        assert_eq!(read_only["approvalPolicy"], "on-request");
        assert!(read_only.get("model").is_none());
    }

    fn effective(thread: &str, model: &str, cwd: &str, approval: &str, sandbox: &str) -> Value {
        serde_json::json!({
            "thread": {"id": thread, "cliVersion": "0.172.0"},
            "model": model,
            "cwd": cwd,
            "approvalPolicy": approval,
            "sandbox": {"type": sandbox, "networkAccess": false},
        })
    }

    #[test]
    fn a_branch_fork_is_the_requested_child() {
        let result = effective(
            "thread-child",
            "gpt-5.5",
            "/srv/branch",
            "never",
            "dangerFullAccess",
        );
        let parsed = parse_thread_result(&result).unwrap();
        assert!(verify_branch_fork(
            &result,
            &parsed,
            "thread-source",
            Path::new("/srv/branch"),
            Some("gpt-5.5"),
            "never",
            "danger-full-access",
        ));
        // Тот же id, чужой каталог, чужая модель и чужая политика — не ветка.
        assert!(!verify_branch_fork(
            &result,
            &parsed,
            "thread-child",
            Path::new("/srv/branch"),
            Some("gpt-5.5"),
            "never",
            "danger-full-access",
        ));
        assert!(!verify_branch_fork(
            &result,
            &parsed,
            "thread-source",
            Path::new("/srv/other"),
            Some("gpt-5.5"),
            "never",
            "danger-full-access",
        ));
        assert!(!verify_branch_fork(
            &result,
            &parsed,
            "thread-source",
            Path::new("/srv/branch"),
            Some("gpt-5.4-mini"),
            "never",
            "danger-full-access",
        ));
        assert!(!verify_branch_fork(
            &result,
            &parsed,
            "thread-source",
            Path::new("/srv/branch"),
            Some("gpt-5.5"),
            "on-request",
            "read-only",
        ));
    }

    #[test]
    fn owner_policy_is_named_for_the_fork() {
        let owner = owner_defaults_from(&serde_json::json!({
            "config": {"approval_policy": "never", "sandbox_mode": "workspace-write"}
        }));
        assert_eq!(
            fork_policy(PermissionMode::Owner, &owner),
            ("never".into(), "workspace-write".into())
        );
        assert_eq!(
            fork_policy(PermissionMode::ReadOnly, &owner),
            ("on-request".into(), "read-only".into())
        );
    }

    #[test]
    fn configured_workspace_details_must_survive_the_fork() {
        let owner = owner_defaults_from(&serde_json::json!({
            "config": {
                "sandbox_mode": "workspace-write",
                "sandbox_workspace_write": {
                    "writable_roots": ["/srv/keep"],
                    "network_access": true
                }
            }
        }));
        let same = serde_json::json!({
            "type": "workspaceWrite",
            "writableRoots": ["/srv/keep"],
            "networkAccess": true
        });
        assert!(configured_sandbox_matches(&same, &owner));
        // Другой корень или сеть — уже не та политика, что задал владелец.
        let other_root = serde_json::json!({
            "type": "workspaceWrite",
            "writableRoots": ["/srv/whole"],
            "networkAccess": true
        });
        assert!(!configured_sandbox_matches(&other_root, &owner));
        let other_network = serde_json::json!({
            "type": "workspaceWrite",
            "writableRoots": ["/srv/keep"],
            "networkAccess": false
        });
        assert!(!configured_sandbox_matches(&other_network, &owner));
    }
}
