//! Чистое описание множественного вопроса Codex: проверка аргументов
//! динамического инструмента, карточка обычного вопроса и обратное
//! преобразование ответа по точным видимым подписям. Регистрации
//! инструмента и отправки успеха здесь нет.
//!
//! Вход уже разобран в `serde_json::Value`: повторяющиеся ключи одного
//! объекта и суррогатные пары потеряны разборщиком раньше нас, поэтому
//! дубликаты ключей этим модулем не обнаруживаются.

use canterlot_proto::requests::{AnswerValue, DecisionPayload};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

pub const TOOL_NAME: &str = "canterlot_ask_multiple_choice";
pub const TOOL_DESCRIPTION: &str = "Ask the owner one non-secret multiple-choice question with two to twelve options; the owner may select one or more options. The result contains only the selected option identifiers and grants no permission, secret, or setting change.";
pub const WORKER_QUESTION_ID: &str = "q0";
/// Версия контракта регистрации динамического инструмента. Меняется только
/// вместе с проверкой нового жизненного цикла на живом CLI.
pub const CONTRACT_VERSION: u32 = 2;
/// Фиксированное предупреждение карточки именно этого инструмента.
pub const NOTICE: &str =
    "Ответ сохранится в истории и может попасть в ветку. Не передавайте секреты";
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 12;
pub const MAX_OPTION_ID_BYTES: usize = 64;
pub const MAX_QUESTION_BYTES: usize = 65_536;
pub const MAX_LABEL_BYTES: usize = 16_384;
/// Тот же предел, что у карточки вопроса Pi (`QUESTION_PAYLOAD_LIMIT`).
pub const MAX_SERIALIZED_BYTES: usize = 240_000;

const OPTION_ID_PATTERN: &str = "^[A-Za-z][A-Za-z0-9_-]*$";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipleChoiceError {
    Malformed,
    UnknownField,
    InvalidQuestion,
    InvalidLabel,
    InvalidOptionId,
    DuplicateOptionId,
    AmbiguousLabel,
    OptionCount,
    TooLarge,
    WrongDecision,
    InvalidAnswer,
}

impl fmt::Display for MultipleChoiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed multiple-choice arguments",
            Self::UnknownField => "unknown field in multiple-choice arguments",
            Self::InvalidQuestion => "invalid question text",
            Self::InvalidLabel => "invalid option label",
            Self::InvalidOptionId => "invalid option id",
            Self::DuplicateOptionId => "duplicate option id",
            Self::AmbiguousLabel => "ambiguous option label",
            Self::OptionCount => "option count out of range",
            Self::TooLarge => "multiple-choice arguments too large",
            Self::WrongDecision => "decision is not a question answer",
            Self::InvalidAnswer => "invalid multiple-choice answer",
        })
    }
}

impl std::error::Error for MultipleChoiceError {}

#[derive(Clone, PartialEq, Eq)]
pub struct MultipleChoiceOption {
    id: String,
    label: String,
}

impl MultipleChoiceOption {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl fmt::Debug for MultipleChoiceOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultipleChoiceOption")
            .field("id_bytes", &self.id.len())
            .field("label_bytes", &self.label.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct MultipleChoiceQuestion {
    question: String,
    options: Vec<MultipleChoiceOption>,
}

impl MultipleChoiceQuestion {
    pub fn question(&self) -> &str {
        &self.question
    }
    pub fn options(&self) -> &[MultipleChoiceOption] {
        &self.options
    }
}

impl fmt::Debug for MultipleChoiceQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MultipleChoiceQuestion")
            .field("question_bytes", &self.question.len())
            .field("option_count", &self.options.len())
            .finish_non_exhaustive()
    }
}

fn check_serialized(value: &Value) -> Result<(), MultipleChoiceError> {
    let bytes = serde_json::to_vec(value).map_err(|_| MultipleChoiceError::Malformed)?;
    if bytes.len() > MAX_SERIALIZED_BYTES {
        return Err(MultipleChoiceError::TooLarge);
    }
    Ok(())
}

// Невидимые по умолчанию кодпоинты переживают NFC и подпись не показывают:
// в проекции сравнения они снимаются, иначе «Да» и «Да» с хвостом из таких
// знаков выглядели бы одинаково, но вели в разные варианты.
fn is_default_ignorable(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

// Управляющие и невидимые приёмы не чинятся подменой, а отклоняются целиком:
// иначе подпись на экране и подпись для сравнения разойдутся. Селекторы
// вида эмодзи (FE0E/FE0F) здесь не запрещены: их допустимость по соседям
// проверяет `validate_display_text`, а в проекции они снимаются.
fn is_forbidden_char(ch: char) -> bool {
    if matches!(ch, '\u{fe0e}' | '\u{fe0f}') {
        return false;
    }
    ch.is_control()
        || is_default_ignorable(ch)
        || matches!(
            ch,
            '\u{2028}'..='\u{2029}' | '\u{2800}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
        )
}

fn validate_display_text(
    text: &str,
    max_bytes: usize,
    invalid: MultipleChoiceError,
) -> Result<(), MultipleChoiceError> {
    if text.len() > max_bytes {
        return Err(MultipleChoiceError::TooLarge);
    }
    let mut chars = text.chars();
    let (Some(first), Some(last)) = (chars.next(), text.chars().next_back()) else {
        return Err(invalid);
    };
    if first.is_whitespace() || last.is_whitespace() || text.chars().any(is_forbidden_char) {
        return Err(invalid);
    }
    // Селектор вида эмодзи допустим только сразу после видимого знака.
    let mut prev: Option<char> = None;
    for ch in text.chars() {
        if matches!(ch, '\u{fe0e}' | '\u{fe0f}')
            && prev.is_none_or(|p| p.is_whitespace() || is_default_ignorable(p) || p == '\u{2800}')
        {
            return Err(invalid);
        }
        prev = Some(ch);
    }
    // Текст только из пробелов и невидимых знаков не показывает ничего.
    if !text
        .chars()
        .any(|ch| !ch.is_whitespace() && !is_default_ignorable(ch) && ch != '\u{2800}')
    {
        return Err(invalid);
    }
    Ok(())
}

fn valid_option_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_OPTION_ID_BYTES
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// Сравнение только для коллизий: отображаемый текст не меняется.
fn normalized_label(label: &str) -> String {
    let visible: String = label
        .nfc()
        .filter(|ch| !is_default_ignorable(*ch) && *ch != '\u{2800}')
        .collect();
    let lowered: String = visible.chars().flat_map(char::to_lowercase).collect();
    let renorm: String = lowered.nfc().collect();
    renorm.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl MultipleChoiceQuestion {
    pub fn parse_arguments(value: &Value) -> Result<Self, MultipleChoiceError> {
        check_serialized(value)?;
        let object = value.as_object().ok_or(MultipleChoiceError::Malformed)?;
        if object
            .keys()
            .any(|k| !matches!(k.as_str(), "question" | "options"))
        {
            return Err(MultipleChoiceError::UnknownField);
        }
        let question = object
            .get("question")
            .and_then(Value::as_str)
            .ok_or(MultipleChoiceError::Malformed)?;
        let raw_options = object
            .get("options")
            .and_then(Value::as_array)
            .ok_or(MultipleChoiceError::Malformed)?;
        validate_display_text(
            question,
            MAX_QUESTION_BYTES,
            MultipleChoiceError::InvalidQuestion,
        )?;
        if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&raw_options.len()) {
            return Err(MultipleChoiceError::OptionCount);
        }
        let mut ids_exact = HashSet::new();
        let mut ids_lower = HashSet::new();
        let mut labels_normalized = HashSet::new();
        let mut options = Vec::with_capacity(raw_options.len());
        for raw in raw_options {
            let option = raw.as_object().ok_or(MultipleChoiceError::Malformed)?;
            if option.keys().any(|k| !matches!(k.as_str(), "id" | "label")) {
                return Err(MultipleChoiceError::UnknownField);
            }
            let id = option
                .get("id")
                .and_then(Value::as_str)
                .ok_or(MultipleChoiceError::Malformed)?;
            let label = option
                .get("label")
                .and_then(Value::as_str)
                .ok_or(MultipleChoiceError::Malformed)?;
            if !valid_option_id(id) {
                return Err(MultipleChoiceError::InvalidOptionId);
            }
            if !ids_exact.insert(id.to_owned()) || !ids_lower.insert(id.to_ascii_lowercase()) {
                return Err(MultipleChoiceError::DuplicateOptionId);
            }
            validate_display_text(label, MAX_LABEL_BYTES, MultipleChoiceError::InvalidLabel)?;
            if !labels_normalized.insert(normalized_label(label)) {
                return Err(MultipleChoiceError::AmbiguousLabel);
            }
            options.push(MultipleChoiceOption {
                id: id.to_owned(),
                label: label.to_owned(),
            });
        }
        let parsed = Self {
            question: question.to_owned(),
            options,
        };
        check_serialized(&parsed.card_payload())?;
        Ok(parsed)
    }

    pub fn card_payload(&self) -> Value {
        json!({
            "questions": [{
                "id": WORKER_QUESTION_ID,
                "text": self.question,
                "header": NOTICE,
                "options": self.options.iter().map(|o| json!({"label": o.label})).collect::<Vec<_>>(),
                "multi_select": true,
                "allow_custom": false,
                "is_secret": false,
            }]
        })
    }

    pub fn map_decision(
        &self,
        decision: &DecisionPayload,
    ) -> Result<Vec<String>, MultipleChoiceError> {
        let DecisionPayload::Question { answers } = decision else {
            return Err(MultipleChoiceError::WrongDecision);
        };
        if answers.len() != 1
            || !crate::adapter::valid_decision("question", &self.card_payload(), decision)
        {
            return Err(MultipleChoiceError::InvalidAnswer);
        }
        let Some(AnswerValue::Multiple(labels)) = answers.get(WORKER_QUESTION_ID) else {
            return Err(MultipleChoiceError::InvalidAnswer);
        };
        if labels.is_empty() {
            return Err(MultipleChoiceError::InvalidAnswer);
        }
        let mut seen = HashSet::new();
        let mut selected = Vec::with_capacity(labels.len());
        for label in labels {
            if !seen.insert(label.as_str()) {
                return Err(MultipleChoiceError::InvalidAnswer);
            }
            let option = self
                .options
                .iter()
                .find(|option| option.label == *label)
                .ok_or(MultipleChoiceError::InvalidAnswer)?;
            selected.push(option.id.clone());
        }
        Ok(selected)
    }

    pub fn selected_output(
        &self,
        decision: &DecisionPayload,
    ) -> Result<Value, MultipleChoiceError> {
        Ok(json!({"selected": self.map_decision(decision)?}))
    }
}

/// Описание динамического инструмента для будущей регистрации в `thread/start`.
pub fn dynamic_tool() -> Value {
    json!({
        "type": "function",
        "name": TOOL_NAME,
        "description": TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["question", "options"],
            "properties": {
                "question": {"type": "string", "minLength": 1, "maxLength": MAX_QUESTION_BYTES},
                "options": {
                    "type": "array",
                    "minItems": MIN_OPTIONS,
                    "maxItems": MAX_OPTIONS,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["id", "label"],
                        "properties": {
                            "id": {"type": "string", "minLength": 1, "maxLength": MAX_OPTION_ID_BYTES, "pattern": OPTION_ID_PATTERN},
                            "label": {"type": "string", "minLength": 1, "maxLength": MAX_LABEL_BYTES}
                        }
                    }
                }
            }
        },
        "outputSchema": {
            "type": "object",
            "additionalProperties": false,
            "required": ["selected"],
            "properties": {
                "selected": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_OPTIONS,
                    "uniqueItems": true,
                    "items": {"type": "string", "minLength": 1, "maxLength": MAX_OPTION_ID_BYTES, "pattern": OPTION_ID_PATTERN}
                }
            }
        }
    })
}

/// Долговечная запись о том, что инструмент зарегистрировал именно этот воркер
/// на своём свежем корневом треде. Не связана с `Seen`: запись «видел инструкции»
/// может быть заменена или унаследована, а право открывать карточку — нет.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub contract_version: u32,
    pub conversation_id: Uuid,
    pub thread_id: String,
    /// SHA-256 канонического пути фактического рулона, возвращённого CLI.
    pub rollout_path_sha256: String,
    /// SHA-256 канонического каталога рулонов дома владельца.
    pub rollout_store_sha256: String,
    /// Физическая идентичность каталога рулонов: замена каталога по тому же
    /// пути или перенацеливание ссылки дают другие dev/ino.
    pub rollout_store_dev: u64,
    pub rollout_store_ino: u64,
}

impl fmt::Debug for Registration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registration")
            .field("contract_version", &self.contract_version)
            .field("conversation_id", &self.conversation_id)
            .field("thread_id_len", &self.thread_id.len())
            .field("rollout_path_sha256_len", &self.rollout_path_sha256.len())
            .field("rollout_store_sha256_len", &self.rollout_store_sha256.len())
            .field(
                "has_store_identity",
                &(self.rollout_store_dev != 0 || self.rollout_store_ino != 0),
            )
            .finish()
    }
}

/// Проверенное доказательство фактического рулона в физическом каталоге рулонов.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutEvidence {
    pub path_sha256: String,
    pub store_sha256: String,
    pub store_dev: u64,
    pub store_ino: u64,
}

impl RolloutEvidence {
    pub fn registration(&self, conversation_id: Uuid, thread_id: &str) -> Registration {
        Registration {
            contract_version: CONTRACT_VERSION,
            conversation_id,
            thread_id: thread_id.to_owned(),
            rollout_path_sha256: self.path_sha256.clone(),
            rollout_store_sha256: self.store_sha256.clone(),
            rollout_store_dev: self.store_dev,
            rollout_store_ino: self.store_ino,
        }
    }
}

fn valid_thread_id(thread_id: &str) -> bool {
    !thread_id.is_empty()
        && thread_id.len() <= 128
        && thread_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn path_sha256(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    Sha256::digest(path.as_os_str().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

/// Сверить фактический рулон, возвращённый запущенным CLI, с физическим
/// каталогом рулонов. Ссылки раскрываются, путь обязан лежать внутри каталога,
/// а имя файла — принадлежать точному треду. Нет файла или каталога — нет права.
pub fn verify_rollout(
    store_root: &Path,
    thread_id: &str,
    rollout_path: Option<&Path>,
) -> Option<RolloutEvidence> {
    if !valid_thread_id(thread_id) {
        return None;
    }
    let rollout_path = rollout_path.filter(|path| path.is_absolute())?;
    let store = std::fs::canonicalize(store_root).ok()?;
    let store_meta = std::fs::metadata(&store).ok()?;
    if !store_meta.is_dir() {
        return None;
    }
    let rollout = std::fs::canonicalize(rollout_path).ok()?;
    let rollout_meta = std::fs::metadata(&rollout).ok()?;
    if !rollout_meta.is_file()
        || rollout == store
        || !rollout.starts_with(&store)
        || rollout
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| !name.ends_with(&format!("-{thread_id}.jsonl")))
    {
        return None;
    }
    use std::os::unix::fs::MetadataExt as _;
    Some(RolloutEvidence {
        path_sha256: path_sha256(&rollout),
        store_sha256: path_sha256(&store),
        store_dev: store_meta.dev(),
        store_ino: store_meta.ino(),
    })
}

/// Версия, которую объявил сам запущенный процесс в ответе `initialize`.
/// `userAgent` имеет вид `<app>/<version> (...)`; предрелизные метки и иной
/// формат не проходят точное сравнение.
pub fn initialize_reports_exact_version(result: &Value, expected: &str) -> bool {
    let Some(user_agent) = result.get("userAgent").and_then(Value::as_str) else {
        return false;
    };
    let Some((app, rest)) = user_agent.split_once('/') else {
        return false;
    };
    if app.is_empty()
        || !app
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return false;
    }
    rest.split_whitespace().next() == Some(expected)
}

fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Каталог записей регистрации рядом с домом canterlot: `<home>-multiple-choice`.
#[derive(Clone, Debug)]
pub struct RegistrationStore {
    dir: PathBuf,
}

impl RegistrationStore {
    pub fn beside_home(home: &Path) -> Option<Self> {
        let mut name: std::ffi::OsString = home.file_name()?.to_os_string();
        name.push("-multiple-choice");
        Some(Self {
            dir: home.with_file_name(name),
        })
    }

    /// Каталог записей воркера без запуска исполнения; путь выбирается так же,
    /// как у `SeenStore::for_worker`.
    pub fn for_worker(
        config: Option<&crate::config::CodexConfig>,
        data_dir: &Path,
    ) -> Option<Self> {
        let home = config
            .and_then(|config| config.home_dir.clone())
            .unwrap_or_else(|| data_dir.join("codex-home"));
        home.is_absolute()
            .then(|| Self::beside_home(&home))
            .flatten()
    }

    /// Убирает записи названных тредов так же безопасно, как `SeenStore::forget`:
    /// идемпотентно, без обхода ссылок и без выхода за каталог записей.
    pub fn forget(&self, thread_ids: &[String]) -> super::seen::Forgotten {
        let mut done = super::seen::Forgotten::default();
        let valid: Vec<&String> = thread_ids
            .iter()
            .filter(|id| {
                let ok = valid_thread_id(id);
                if !ok {
                    done.skipped += 1;
                }
                ok
            })
            .collect();
        let lost = u32::try_from(valid.len()).unwrap_or(u32::MAX);
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return done,
            _ => {
                done.failed += lost;
                return done;
            }
        }
        for id in valid {
            let Some(path) = self.path(id) else {
                done.skipped += 1;
                continue;
            };
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => done.skipped += 1,
                Ok(_) => match std::fs::remove_file(&path) {
                    Ok(()) => done.removed += 1,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => done.failed += 1,
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => done.failed += 1,
            }
        }
        done
    }

    fn path(&self, thread_id: &str) -> Option<PathBuf> {
        valid_thread_id(thread_id).then(|| self.dir.join(format!("{thread_id}.json")))
    }

    /// Чтение без перехода по ссылкам: каталог и файл обязаны быть обычными.
    pub fn read(&self, thread_id: &str) -> Option<Registration> {
        let path = self.path(thread_id)?;
        let dir_meta = std::fs::symlink_metadata(&self.dir).ok()?;
        if !dir_meta.file_type().is_dir() {
            return None;
        }
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() || meta.len() > 4096 {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&path)
            .ok()?;
        let mut body = Vec::new();
        let mut reader = file.take(4097);
        reader.read_to_end(&mut body).ok()?;
        if body.len() > 4096 {
            return None;
        }
        let registration: Registration = serde_json::from_slice(&body).ok()?;
        (registration.contract_version == CONTRACT_VERSION
            && registration.thread_id == thread_id
            && valid_thread_id(&registration.thread_id)
            && valid_sha256_hex(&registration.rollout_path_sha256)
            && valid_sha256_hex(&registration.rollout_store_sha256))
        .then_some(registration)
    }

    /// Атомарная запись `0600`: временный файл, fsync, rename, fsync каталога.
    /// Уже существующая другая запись того же треда не перезаписывается.
    pub fn write(&self, registration: &Registration) -> io::Result<()> {
        if registration.contract_version != CONTRACT_VERSION
            || !valid_thread_id(&registration.thread_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid registration",
            ));
        }
        let path = self.path(&registration.thread_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "thread id is not a file name")
        })?;
        match std::fs::symlink_metadata(&self.dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "registration directory is not a plain directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.dir)?;
            }
            Err(error) => return Err(error),
        }
        // Существующий файл того же треда не перезаписываем, даже если он битый
        // или не обычный: иначе подмена/порча открыла бы право новым содержимым.
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_file()
                && self.read(&registration.thread_id).as_ref() == Some(registration)
            {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "thread already has another registration",
            ));
        }
        let body = serde_json::to_vec(registration).map_err(io::Error::other)?;
        let temporary = self.dir.join(format!(
            ".{}.{}.tmp",
            registration.thread_id,
            Uuid::now_v7().simple()
        ));
        let written = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&temporary)?;
            file.write_all(&body)?;
            file.sync_all()?;
            // `hard_link` не перезаписывает гонку: если файл появился между
            // проверкой и записью, ссылка не создастся.
            std::fs::hard_link(&temporary, &path)?;
            if let Err(error) = std::fs::remove_file(&temporary) {
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
            if self.read(&registration.thread_id).as_ref() == Some(registration) {
                return Ok(());
            }
        }
        written?;
        std::fs::File::open(&self.dir)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::valid_decision;
    use std::collections::BTreeMap;

    fn valid_args() -> Value {
        json!({
            "question": "Pick deployment options?",
            "options": [
                {"id": "alpha", "label": "Alpha"},
                {"id": "beta", "label": "Beta"},
                {"id": "gamma", "label": "Gamma"}
            ]
        })
    }

    fn parse(value: &Value) -> Result<MultipleChoiceQuestion, MultipleChoiceError> {
        MultipleChoiceQuestion::parse_arguments(value)
    }

    fn question_decision(answers: BTreeMap<String, AnswerValue>) -> DecisionPayload {
        DecisionPayload::Question { answers }
    }

    fn multiple(labels: &[&str]) -> DecisionPayload {
        question_decision(BTreeMap::from([(
            WORKER_QUESTION_ID.to_owned(),
            AnswerValue::Multiple(labels.iter().map(|s| (*s).to_owned()).collect()),
        )]))
    }

    #[test]
    fn accepts_valid_arguments_card_and_answer() {
        let parsed = parse(&valid_args()).expect("valid arguments");
        assert_eq!(parsed.question(), "Pick deployment options?");
        assert_eq!(parsed.options().len(), 3);
        assert_eq!(parsed.options()[0].id(), "alpha");
        assert_eq!(parsed.options()[0].label(), "Alpha");

        let card = parsed.card_payload();
        let questions = card["questions"].as_array().expect("questions");
        assert_eq!(questions.len(), 1);
        let q = &questions[0];
        assert_eq!(q["id"], WORKER_QUESTION_ID);
        assert_eq!(q["text"], "Pick deployment options?");
        assert_eq!(q["header"], NOTICE);
        assert_eq!(
            q["header"],
            "Ответ сохранится в истории и может попасть в ветку. Не передавайте секреты"
        );
        assert!(q.get("notice").is_none());
        assert_eq!(q["multi_select"], true);
        assert_eq!(q["allow_custom"], false);
        assert_eq!(q["is_secret"], false);
        assert_eq!(q["options"][0]["label"], "Alpha");
        assert_eq!(q["options"][0].as_object().unwrap().len(), 1);
        assert!(serde_json::to_vec(&card).unwrap().len() <= MAX_SERIALIZED_BYTES);

        let decision = multiple(&["Gamma", "Alpha"]);
        assert!(valid_decision("question", &card, &decision));
        assert_eq!(
            parsed.map_decision(&decision).expect("mapped"),
            ["gamma", "alpha"]
        );
        assert_eq!(
            parsed.selected_output(&decision).expect("output"),
            json!({"selected": ["gamma", "alpha"]})
        );
    }

    #[test]
    fn dynamic_tool_schema_is_exact_and_grants_nothing() {
        let tool = dynamic_tool();
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], TOOL_NAME);
        assert_eq!(tool["name"], "canterlot_ask_multiple_choice");
        assert!(tool.get("namespace").is_none());
        let description = tool["description"].as_str().expect("description");
        assert!(description.contains("non-secret"));
        assert!(description.contains("grants no permission"));
        let input = &tool["inputSchema"];
        assert_eq!(input["type"], "object");
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["question", "options"]));
        assert_eq!(
            input["properties"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["options", "question"]
        );
        assert_eq!(input["properties"]["question"]["type"], "string");
        let options = &input["properties"]["options"];
        assert_eq!(options["type"], "array");
        assert_eq!(options["minItems"], MIN_OPTIONS);
        assert_eq!(options["maxItems"], MAX_OPTIONS);
        let item = &options["items"];
        assert_eq!(item["additionalProperties"], false);
        assert_eq!(item["required"], json!(["id", "label"]));
        assert_eq!(item["properties"]["id"]["pattern"], OPTION_ID_PATTERN);
        assert_eq!(item["properties"]["id"]["maxLength"], MAX_OPTION_ID_BYTES);
        assert_eq!(item["properties"]["label"]["type"], "string");
        let output = &tool["outputSchema"];
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(output["required"], json!(["selected"]));
        assert_eq!(output["properties"]["selected"]["minItems"], 1);
        assert_eq!(output["properties"]["selected"]["maxItems"], MAX_OPTIONS);
        assert_eq!(output["properties"]["selected"]["uniqueItems"], true);
    }

    #[test]
    fn rejects_unknown_top_level_fields_including_secret_flags() {
        for extra in [
            "is_secret",
            "isSecret",
            "allow_custom",
            "allow_other",
            "multi_select",
            "permissions",
            "namespace",
            "selected",
            "description",
        ] {
            let mut args = valid_args();
            args.as_object_mut()
                .unwrap()
                .insert(extra.into(), json!(true));
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::UnknownField),
                "extra field {extra}"
            );
        }
        let mut args = valid_args();
        args.as_object_mut().unwrap().remove("question");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        assert_eq!(parse(&json!([])), Err(MultipleChoiceError::Malformed));
        assert_eq!(parse(&Value::Null), Err(MultipleChoiceError::Malformed));
    }

    #[test]
    fn rejects_wrong_types_and_option_unknown_fields() {
        let mut args = valid_args();
        args["question"] = json!(42);
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"] = json!({"id": "alpha"});
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0]["id"] = json!(1);
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0].as_object_mut().unwrap().remove("label");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
        let mut args = valid_args();
        args["options"][0]
            .as_object_mut()
            .unwrap()
            .insert("description".into(), json!("x"));
        assert_eq!(parse(&args), Err(MultipleChoiceError::UnknownField));
        let mut args = valid_args();
        args["options"][0] = json!("Alpha");
        assert_eq!(parse(&args), Err(MultipleChoiceError::Malformed));
    }

    #[test]
    fn rejects_unsafe_or_duplicate_option_ids() {
        for bad_id in [
            "",
            "1alpha",
            "_alpha",
            "-alpha",
            "a b",
            "a/b",
            "a.b",
            "альфа",
            "a\u{200b}b",
        ] {
            let mut args = valid_args();
            args["options"][0]["id"] = json!(bad_id);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidOptionId),
                "id {bad_id:?}"
            );
        }
        let mut args = valid_args();
        args["options"][0]["id"] = json!("a".repeat(MAX_OPTION_ID_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::InvalidOptionId));

        let mut args = valid_args();
        args["options"][1]["id"] = json!("alpha");
        assert_eq!(parse(&args), Err(MultipleChoiceError::DuplicateOptionId));

        let mut args = valid_args();
        args["options"][1]["id"] = json!("ALPHA");
        assert_eq!(
            parse(&args),
            Err(MultipleChoiceError::DuplicateOptionId),
            "case-only id difference"
        );
    }

    #[test]
    fn rejects_blank_outer_whitespace_control_and_invisible_text() {
        for bad in [
            "",
            "   ",
            " Question?",
            "Question? ",
            "\u{a0}Question?",
            "Question?\n",
            "What\tis?",
            "What\u{0}is?",
            "What\u{202e}is?",
            "What\u{200b}is?",
            "What\u{feff}is?",
            "What\u{ad}is?",
        ] {
            let mut args = valid_args();
            args["question"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidQuestion),
                "question {bad:?}"
            );
            let mut args = valid_args();
            args["options"][0]["label"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidLabel),
                "label {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_labels_that_collide_after_display_normalization() {
        let cases: [[&str; 2]; 5] = [
            ["Alpha", "alpha"],
            ["Alpha", "Alpha"],
            ["A  B", "A B"],
            ["A B", "A\u{a0}B"],
            ["Cafe\u{301}", "Caf\u{e9}"],
        ];
        for [first, second] in cases {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(first);
            args["options"][1]["label"] = json!(second);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::AmbiguousLabel),
                "labels {first:?} / {second:?}"
            );
        }
    }

    #[test]
    fn rejects_blank_fillers_and_default_ignorable_only_text() {
        for bad in [
            "\u{3164}",
            "\u{ffa0}",
            "\u{2800}",
            "\u{fe0f}",
            "\u{fe0e}",
            "\u{e0100}",
            "\u{e0001}",
            "\u{180b}",
            "\u{180d}",
            "\u{3164}\u{3164}",
            "\u{fe0f}\u{fe0f}",
            "Да\u{3164}",
            "Да\u{2800}",
            "Да\u{ffa0}",
            "Да\u{e0061}",
            "Да\u{e0100}",
            "Да\u{180b}",
            "Да\u{180c}",
            "Да\u{180f}",
            "\u{e0061}Да",
        ] {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidLabel),
                "label {bad:?}"
            );
        }
        for bad in ["\u{3164}", "\u{2800}", "\u{fe0f}", "\u{e0100}", "\u{180b}"] {
            let mut args = valid_args();
            args["question"] = json!(bad);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::InvalidQuestion),
                "question {bad:?}"
            );
        }
    }

    #[test]
    fn rejects_labels_colliding_after_stripping_default_ignorables() {
        for [first, second] in [
            ["Да", "Да\u{fe0f}"],
            ["Да\u{fe0f}", "Да"],
            ["Сердце \u{2764}\u{fe0f}", "Сердце \u{2764}"],
        ] {
            let mut args = valid_args();
            args["options"][0]["label"] = json!(first);
            args["options"][1]["label"] = json!(second);
            assert_eq!(
                parse(&args),
                Err(MultipleChoiceError::AmbiguousLabel),
                "labels {first:?} / {second:?}"
            );
        }
        let mut args = valid_args();
        args["options"][1]["label"] = json!("Да\u{e0061}");
        args["options"][0]["label"] = json!("Да");
        assert_eq!(parse(&args), Err(MultipleChoiceError::InvalidLabel));
    }

    #[test]
    fn accepts_legitimate_cyrillic_combining_and_emoji_variation() {
        let args = json!({
            "question": "Выберите варианты?",
            "options": [
                {"id": "da", "label": "Да"},
                {"id": "net", "label": "Нет"},
                {"id": "cafe", "label": "Cafe\u{301}"},
                {"id": "heart", "label": "Сердце \u{2764}\u{fe0f}"},
                {"id": "fly", "label": "Самолёт \u{2708}\u{fe0f}"}
            ]
        });
        let parsed = parse(&args).expect("legitimate text");
        // Отображаемая подпись не переписывается: вариант селектора остаётся.
        assert_eq!(
            parsed.card_payload()["questions"][0]["options"][3]["label"],
            "Сердце \u{2764}\u{fe0f}"
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["Cafe\u{301}", "Сердце \u{2764}\u{fe0f}", "Да"])),
            Ok(vec!["cafe".to_owned(), "heart".to_owned(), "da".to_owned()])
        );
    }

    #[test]
    fn rejects_option_counts_outside_two_to_twelve() {
        let mut args = valid_args();
        args["options"] = json!([{"id": "alpha", "label": "Alpha"}]);
        assert_eq!(parse(&args), Err(MultipleChoiceError::OptionCount));
        let mut args = valid_args();
        args["options"] = Value::Array(
            (0..13)
                .map(|i| json!({"id": format!("opt{i}"), "label": format!("Option {i}")}))
                .collect(),
        );
        assert_eq!(parse(&args), Err(MultipleChoiceError::OptionCount));
        // Boundary counts are accepted.
        let mut two = valid_args();
        two["options"].as_array_mut().unwrap().truncate(2);
        assert!(parse(&two).is_ok());
        let mut twelve = valid_args();
        twelve["options"] = Value::Array(
            (0..12)
                .map(|i| json!({"id": format!("opt{i}"), "label": format!("Option {i}")}))
                .collect(),
        );
        assert!(parse(&twelve).is_ok());
    }

    #[test]
    fn rejects_byte_bounds_and_overall_serialized_size() {
        let mut args = valid_args();
        args["question"] = json!("a".repeat(MAX_QUESTION_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));

        let mut args = valid_args();
        args["options"][0]["label"] = json!("a".repeat(MAX_LABEL_BYTES + 1));
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));

        // Each field is within its own bound, together over the card ceiling.
        let mut args = valid_args();
        args["question"] = json!("q".repeat(MAX_QUESTION_BYTES));
        args["options"] = Value::Array(
            (0..12)
                .map(|i| {
                    let mut label = format!("L{i:02}-");
                    label.push_str(&"b".repeat(MAX_LABEL_BYTES - label.len()));
                    json!({"id": format!("opt{i}"), "label": label})
                })
                .collect(),
        );
        assert_eq!(parse(&args), Err(MultipleChoiceError::TooLarge));
    }

    #[test]
    fn answer_mapping_rejects_wrong_kind_and_forged_answers() {
        let parsed = parse(&valid_args()).expect("valid");
        let permission = DecisionPayload::Permission {
            behavior: canterlot_proto::requests::PermissionBehavior::Allow,
            message: None,
        };
        assert_eq!(
            parsed.map_decision(&permission),
            Err(MultipleChoiceError::WrongDecision)
        );

        let single = question_decision(BTreeMap::from([(
            WORKER_QUESTION_ID.to_owned(),
            AnswerValue::Single("Alpha".into()),
        )]));
        assert_eq!(
            parsed.map_decision(&single),
            Err(MultipleChoiceError::InvalidAnswer)
        );

        for labels in [
            vec![],
            vec!["Alpha", "Alpha"],
            vec!["alpha"],
            vec!["Forged"],
            vec!["Custom text"],
            vec![" Alpha"],
            vec!["alpha"],
            vec!["Cafe\u{301}"],
        ] {
            assert_eq!(
                parsed.map_decision(&multiple_owned(&labels)),
                Err(MultipleChoiceError::InvalidAnswer),
                "labels {labels:?}"
            );
        }

        let wrong_id = question_decision(BTreeMap::from([(
            "q1".to_owned(),
            AnswerValue::Multiple(vec!["Alpha".into()]),
        )]));
        assert_eq!(
            parsed.map_decision(&wrong_id),
            Err(MultipleChoiceError::InvalidAnswer)
        );

        let mut extra = multiple(&["Alpha"]);
        if let DecisionPayload::Question { answers } = &mut extra {
            answers.insert("q1".to_owned(), AnswerValue::Multiple(vec!["Beta".into()]));
        }
        assert_eq!(
            parsed.map_decision(&extra),
            Err(MultipleChoiceError::InvalidAnswer)
        );
        assert_eq!(
            parsed.map_decision(&question_decision(BTreeMap::new())),
            Err(MultipleChoiceError::InvalidAnswer)
        );
    }

    fn multiple_owned(labels: &[&str]) -> DecisionPayload {
        multiple(labels)
    }

    #[test]
    fn answer_mapping_requires_exact_label_not_a_unicode_variant() {
        let args = json!({
            "question": "Pick?",
            "options": [
                {"id": "cafe", "label": "Caf\u{e9}"},
                {"id": "tea", "label": "Tea"}
            ]
        });
        let parsed = parse(&args).expect("valid");
        assert_eq!(
            parsed.map_decision(&multiple(&["Caf\u{e9}", "Tea"])),
            Ok(vec!["cafe".to_owned(), "tea".to_owned()])
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["Cafe\u{301}"])),
            Err(MultipleChoiceError::InvalidAnswer)
        );
        assert_eq!(
            parsed.map_decision(&multiple(&["CAF\u{c9}"])),
            Err(MultipleChoiceError::InvalidAnswer)
        );
    }

    #[test]
    fn debug_does_not_reflect_question_or_labels() {
        let parsed = parse(&valid_args()).expect("valid");
        let rendered = format!("{parsed:?} {:?}", parsed.options()[0]);
        assert!(!rendered.contains("Pick deployment options?"));
        assert!(!rendered.contains("Alpha"));
        assert!(!rendered.contains("alpha"));
    }

    fn rollout_registration(home: &Path, conversation: Uuid, thread_id: &str) -> Registration {
        let sessions = home.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join(format!("rollout-{thread_id}.jsonl"));
        if !rollout.exists() {
            std::fs::write(&rollout, b"{}\n").unwrap();
        }
        verify_rollout(&sessions, thread_id, Some(&rollout))
            .unwrap()
            .registration(conversation, thread_id)
    }

    #[test]
    fn initialize_version_evidence_requires_exact_running_version_shape() {
        assert!(initialize_reports_exact_version(
            &json!({"userAgent": "canterlot/0.177.4 (Linux; x86_64)"}),
            "0.177.4"
        ));
        assert!(initialize_reports_exact_version(
            &json!({"userAgent": "codex_cli_rs/0.177.4"}),
            "0.177.4"
        ));
        assert!(!initialize_reports_exact_version(
            &json!({"userAgent": "canterlot/0.177.3 (Linux)"}),
            "0.177.4"
        ));
        assert!(!initialize_reports_exact_version(
            &json!({"userAgent": "canterlot/0.177.4-alpha (Linux)"}),
            "0.177.4"
        ));
        assert!(!initialize_reports_exact_version(
            &json!({"codexHome": "/h"}),
            "0.177.4"
        ));
        assert!(!initialize_reports_exact_version(
            &json!({"userAgent": ""}),
            "0.177.4"
        ));
    }

    #[test]
    fn rollout_evidence_binds_actual_path_and_physical_store_identity() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let owner = root.path().join("owner-home");
        let sessions = owner.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let rollout = sessions.join("rollout-thread-1.jsonl");
        std::fs::write(&rollout, b"{}").unwrap();
        let original = verify_rollout(&sessions, "thread-1", Some(&rollout)).unwrap();
        assert_eq!(
            verify_rollout(&sessions, "thread-2", Some(&rollout)),
            None,
            "the returned path belongs to the exact thread"
        );
        assert_eq!(verify_rollout(&sessions, "thread-1", None), None);
        // Законное общее хранилище: путь через ссылку другого дома канонизируется
        // к тому же каталогу и даёт то же доказательство.
        let other_home = root.path().join("clean-home");
        std::fs::create_dir_all(&other_home).unwrap();
        symlink(&sessions, other_home.join("sessions")).unwrap();
        let through_link = other_home.join("sessions").join("rollout-thread-1.jsonl");
        assert_eq!(
            verify_rollout(&sessions, "thread-1", Some(&through_link)),
            Some(original.clone())
        );
        // Замена каталога по тому же пути на восстановленную копию: тот же путь и
        // имя файла, но другой физический каталог.
        let old_sessions = owner.join("old-sessions");
        std::fs::rename(&sessions, &old_sessions).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(&rollout, b"{}").unwrap();
        let replaced = verify_rollout(&sessions, "thread-1", Some(&rollout)).unwrap();
        assert_ne!(replaced, original);
        // Ссылка, перенацеленная на другой каталог, тоже не проходит ту же привязку.
        let alt = owner.join("alt-sessions");
        std::fs::create_dir_all(&alt).unwrap();
        let alt_rollout = alt.join("rollout-thread-1.jsonl");
        std::fs::write(&alt_rollout, b"{}").unwrap();
        std::fs::remove_dir_all(&sessions).unwrap();
        symlink(&alt, &sessions).unwrap();
        let retargeted = verify_rollout(&sessions, "thread-1", Some(&rollout)).unwrap();
        assert_ne!(retargeted, original);
        assert_ne!(retargeted, replaced);
    }

    #[test]
    fn registration_roundtrips_and_refuses_another_record_for_the_same_thread() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("codex-home");
        let store = RegistrationStore::beside_home(&home).unwrap();
        let conversation = Uuid::now_v7();
        let registration = rollout_registration(&home, conversation, "thread-1");
        assert_eq!(store.read("thread-1"), None);
        store.write(&registration).unwrap();
        assert_eq!(store.read("thread-1"), Some(registration.clone()));
        // Тот же повтор идемпотентен.
        store.write(&registration).unwrap();
        let other = rollout_registration(&home, Uuid::now_v7(), "thread-1");
        assert_eq!(
            store.write(&other).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(store.read("thread-1"), Some(registration));
    }

    #[test]
    fn forget_removes_only_named_registration_records_and_skips_links_or_dirs() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("codex-home");
        let store = RegistrationStore::beside_home(&home).unwrap();
        for id in ["thread-a", "thread-b", "thread-keep"] {
            store
                .write(&rollout_registration(&home, Uuid::now_v7(), id))
                .unwrap();
        }
        let target = root.path().join("outside.json");
        std::fs::write(&target, b"{}").unwrap();
        symlink(&target, store.dir.join("thread-link.json")).unwrap();
        std::fs::create_dir(store.dir.join("thread-dir.json")).unwrap();
        let ids: Vec<String> = [
            "thread-a",
            "thread-b",
            "thread-link",
            "thread-dir",
            "thread-missing",
            "../outside",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let done = store.forget(&ids);
        assert_eq!((done.removed, done.skipped, done.failed), (3, 2, 0));
        assert!(store.read("thread-a").is_none());
        assert!(store.read("thread-b").is_none());
        assert!(
            store.read("thread-keep").is_some(),
            "unrelated record stays"
        );
        assert!(target.exists(), "link target outside is untouched");
        assert!(std::fs::symlink_metadata(store.dir.join("thread-link.json")).is_err());
        assert!(store.dir.join("thread-dir.json").is_dir());
        let repeated = store.forget(&ids);
        assert_eq!(
            (repeated.removed, repeated.skipped, repeated.failed),
            (0, 2, 0)
        );
        // Каталог записей, подменённый ссылкой, не обходится и даёт ошибку.
        let moved = root.path().join("moved");
        std::fs::rename(&store.dir, &moved).unwrap();
        symlink(&moved, &store.dir).unwrap();
        let failed = store.forget(&["thread-keep".into()]);
        assert_eq!((failed.removed, failed.failed), (0, 1));
        assert!(moved.join("thread-keep.json").exists());
    }

    #[test]
    fn registration_read_does_not_follow_symlinks_or_trust_bad_names() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("codex-home");
        let store = RegistrationStore::beside_home(&home).unwrap();
        let registration = rollout_registration(&home, Uuid::now_v7(), "thread-1");
        store.write(&registration).unwrap();
        let target = root.path().join("target.json");
        std::fs::write(&target, serde_json::to_vec(&registration).unwrap()).unwrap();
        symlink(&target, store.dir.join("thread-link.json")).unwrap();
        assert_eq!(store.read("thread-link"), None);
        assert_eq!(store.read("../thread-1"), None);
        std::fs::write(store.dir.join("thread-corrupt.json"), b"{not json").unwrap();
        assert_eq!(store.read("thread-corrupt"), None);
        assert_eq!(store.read("thread-1"), Some(registration));
        // Каталог, подменённый ссылкой, не читается и не обновляется.
        let moved = root.path().join("moved");
        std::fs::rename(&store.dir, &moved).unwrap();
        symlink(&moved, &store.dir).unwrap();
        assert_eq!(store.read("thread-1"), None);
        let other = rollout_registration(&home, Uuid::now_v7(), "thread-2");
        assert!(store.write(&other).is_err());
        assert!(!moved.join("thread-2.json").exists());
    }
}
