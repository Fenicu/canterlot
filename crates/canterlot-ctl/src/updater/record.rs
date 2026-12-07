//! Запись прогона обновления: `/state/run.json` (атомарная замена) и журнал прогона
//! `/state/runs/<id>.log` с потолком размера. Запись читают и `serve`, и helper,
//! поэтому схема версионирована, а незнакомое состояние сохраняется как есть.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::CtlError;

/// Версия схемы записи. Старый `serve` запускает новый helper и наоборот, поэтому
/// поля только добавляются, а состояние читается терпимо.
pub const SCHEMA: u32 = 1;
/// Потолок журнала прогона: он остаётся на томе обновлений до следующего прогона.
pub const LOG_CAP: usize = 256 * 1024;
/// Сколько принятых запросов помнить для идемпотентности повторной доставки.
pub const REQUESTS_CAP: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub at: DateTime<Utc>,
    pub text: String,
}

/// Состояние прогона. Незнакомое значение (запись новее этого бинаря) не теряется:
/// оно читается как `Other` и печатается владельцу как есть.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Downloading,
    Verifying,
    Applying,
    WaitingInit,
    Restoring,
    Done,
    Restored,
    Failed,
    Other(String),
}

impl State {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Idle => "idle",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Applying => "applying",
            Self::WaitingInit => "waiting_init",
            Self::Restoring => "restoring",
            Self::Done => "done",
            Self::Restored => "restored",
            Self::Failed => "failed",
            Self::Other(text) => text,
        }
    }

    /// Прогон ещё держит установку: второй запрос на обновление не начинается.
    /// Незнакомое состояние считается активным: запись новее этого бинаря нельзя
    /// ни прервать, ни начать поверх неё второй прогон.
    pub fn is_active(&self) -> bool {
        match self {
            Self::Downloading
            | Self::Verifying
            | Self::Applying
            | Self::WaitingInit
            | Self::Restoring
            | Self::Other(_) => true,
            Self::Idle | Self::Done | Self::Restored | Self::Failed => false,
        }
    }
}

impl Serialize for State {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for State {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(match text.as_str() {
            "idle" => Self::Idle,
            "downloading" => Self::Downloading,
            "verifying" => Self::Verifying,
            "applying" => Self::Applying,
            "waiting_init" => Self::WaitingInit,
            "restoring" => Self::Restoring,
            "done" => Self::Done,
            "restored" => Self::Restored,
            "failed" => Self::Failed,
            _ => Self::Other(text),
        })
    }
}

fn default_schema() -> u32 {
    SCHEMA
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub id: String,
    /// Установленная версия на момент запроса.
    pub from: String,
    /// Целевая версия обновления.
    pub target: String,
    /// Идентификатор запроса хаба: повторная доставка возвращает тот же прогон.
    #[serde(default)]
    pub request_id: Option<String>,
    pub state: State,
    /// Фаза изменений файлов; пишется до необратимого шага, чтобы её прочитал следующий процесс.
    #[serde(default)]
    pub phase: Option<String>,
    /// Файлы установки уже заменялись в этом прогоне: повтор после сбоя проходит preflight
    /// как продолжение, а не как новый прогон по старым файлам.
    #[serde(default)]
    pub files_replaced: bool,
    /// Репозитории образов установки: по ним helper чистит только свои старые образы.
    #[serde(default)]
    pub repositories: Vec<String>,
    /// Контейнер helper, если `serve` уже его запустил.
    #[serde(default)]
    pub helper: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Итог по матрице: `done`, `restored`, `failed`.
    #[serde(default)]
    pub outcome: Option<String>,
    /// Машинный код причины отказа или сбоя.
    #[serde(default)]
    pub error_code: Option<String>,
    /// Цель отказала после точки невозврата: автоматического отката больше не будет.
    #[serde(default)]
    pub sticky_no_restore: bool,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
}

impl RunRecord {
    pub fn new(id: impl Into<String>, from: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA,
            id: id.into(),
            from: from.into(),
            target: target.into(),
            request_id: None,
            state: State::Idle,
            phase: None,
            files_replaced: false,
            repositories: Vec::new(),
            helper: None,
            steps: Vec::new(),
            outcome: None,
            error_code: None,
            sticky_no_restore: false,
            started_at: Utc::now(),
            finished_at: None,
        }
    }

    pub fn step(&mut self, text: impl Into<String>) {
        self.steps.push(Step {
            at: Utc::now(),
            text: text.into(),
        });
    }

    /// Запись прогона в терминальном состоянии: helper больше не работает.
    pub fn settled(&self) -> bool {
        matches!(
            self.state,
            State::Done | State::Restored | State::Failed | State::Idle
        ) || !self.state.is_active()
    }
}

pub fn run_path(state: &Path) -> PathBuf {
    state.join("run.json")
}

pub fn log_path(state: &Path, id: &str) -> PathBuf {
    state.join("runs").join(format!("{id}.log"))
}

/// Читает запись; отсутствие файла — не ошибка.
pub fn load(state: &Path) -> Result<Option<RunRecord>, CtlError> {
    match fs::read(run_path(state)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Атомарная замена: временный файл рядом, fsync, rename, fsync каталога.
pub fn save(state: &Path, record: &RunRecord) -> Result<(), CtlError> {
    fs::create_dir_all(state)?;
    let bytes = serde_json::to_vec_pretty(record)?;
    crate::fsx::write_atomic_mode(&run_path(state), &bytes, 0o600)
}

/// Дописывает строку в журнал прогона, удерживая размер под потолком.
pub fn append_log(state: &Path, id: &str, text: &str) -> Result<(), CtlError> {
    let dir = state.join("runs");
    fs::create_dir_all(&dir)?;
    let path = log_path(state, id);
    let line = format!("{} {text}\n", Utc::now().to_rfc3339());
    let existing = fs::read(&path).unwrap_or_default();
    if existing.len() + line.len() <= LOG_CAP {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(line.as_bytes())?;
        return Ok(());
    }
    // Оставляем вторую половину журнала с границы символа: начало уже не нужно.
    let mut cut = existing.len().saturating_sub(LOG_CAP / 2);
    while cut < existing.len() && !is_char_boundary(&existing, cut) {
        cut += 1;
    }
    let mut kept = existing[cut..].to_vec();
    kept.extend_from_slice(line.as_bytes());
    crate::fsx::write_atomic_mode(&path, &kept, 0o600)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequestEntry {
    id: String,
    run: String,
}

fn requests_path(state: &Path) -> PathBuf {
    state.join("requests.json")
}

/// Принятый запрос → прогон. Хранится ограниченный хвост: повторная доставка после
/// перезапуска не должна начинать второй прогон.
pub fn request_run(state: &Path, request_id: &str) -> Result<Option<String>, CtlError> {
    let entries = load_requests(state)?;
    Ok(entries
        .into_iter()
        .rev()
        .find(|entry| entry.id == request_id)
        .map(|entry| entry.run))
}

pub fn remember_request(state: &Path, request_id: &str, run_id: &str) -> Result<(), CtlError> {
    fs::create_dir_all(state)?;
    let mut entries = load_requests(state)?;
    entries.retain(|entry| entry.id != request_id);
    entries.push(RequestEntry {
        id: request_id.to_owned(),
        run: run_id.to_owned(),
    });
    if entries.len() > REQUESTS_CAP {
        let extra = entries.len() - REQUESTS_CAP;
        entries.drain(..extra);
    }
    let bytes = serde_json::to_vec_pretty(&entries)?;
    crate::fsx::write_atomic_mode(&requests_path(state), &bytes, 0o600)
}

fn load_requests(state: &Path) -> Result<Vec<RequestEntry>, CtlError> {
    match fs::read(requests_path(state)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn is_char_boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || at == bytes.len() || (bytes[at] & 0b1100_0000) != 0b1000_0000
}
