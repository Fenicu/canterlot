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

fn default_revision() -> u64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default = "default_schema")]
    pub schema: u32,
    /// Монотонная ревизия записи прогона: растёт только при изменении видимой записи.
    #[serde(default = "default_revision")]
    pub revision: u64,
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
    /// Запись намерения передать запуск helper до возможного эффекта; потеря записи
    /// результата после этого не разрешает повторный запуск.
    #[serde(default)]
    pub handoff_started: bool,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    /// Прежний завершённый прогон рядом с текущим, чтобы владелец мог восстановить его после потери локального состояния.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<RunRecord>>,
}

impl PartialEq for RunRecord {
    fn eq(&self, other: &Self) -> bool {
        // Ревизия — служебный учёт хранения, а не часть тождества прогона для сравнения.
        self.schema == other.schema
            && self.id == other.id
            && self.from == other.from
            && self.target == other.target
            && self.request_id == other.request_id
            && self.state == other.state
            && self.phase == other.phase
            && self.files_replaced == other.files_replaced
            && self.repositories == other.repositories
            && self.helper == other.helper
            && self.steps == other.steps
            && self.outcome == other.outcome
            && self.error_code == other.error_code
            && self.sticky_no_restore == other.sticky_no_restore
            && self.handoff_started == other.handoff_started
            && self.started_at == other.started_at
            && self.finished_at == other.finished_at
            && self.previous == other.previous
    }
}

impl Eq for RunRecord {}

impl RunRecord {
    pub fn new(id: impl Into<String>, from: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            schema: SCHEMA,
            revision: default_revision(),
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
            handoff_started: false,
            started_at: Utc::now(),
            finished_at: None,
            previous: None,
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
/// Ревизия растёт только при изменении самой записи, чтобы повторное чтение могло отличить старый снимок.
pub fn save(state: &Path, record: &RunRecord) -> Result<(), CtlError> {
    fs::create_dir_all(state)?;
    let stored = match load(state) {
        Ok(record) => record,
        Err(err) => {
            // Повреждённую запись нельзя молча считать прежней: новая ревизия всё равно должна быть выше.
            eprintln!("updater: previous run record is unreadable: {err}");
            None
        }
    };
    let mut out = record.clone();
    match stored {
        Some(previous) => {
            let mut probe = out.clone();
            probe.revision = previous.revision;
            if probe != previous {
                out.revision = out.revision.max(previous.revision.saturating_add(1));
            } else {
                out.revision = previous.revision;
            }
        }
        None => {
            if out.revision == 0 {
                out.revision = default_revision();
            }
        }
    }
    let bytes = serde_json::to_vec_pretty(&out)?;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestBinding {
    pub id: String,
    pub run: String,
    /// Неизменная цель заявки, сохранённая вместе со связью прогона.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Версия хаба при первом принятии заявки, хранится как свидетельство.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_version: Option<String>,
    /// Прогон уже сохранён в `run.json`; одна лишь резервация не даёт 202.
    #[serde(default)]
    pub committed: bool,
}

fn requests_path(state: &Path) -> PathBuf {
    state.join("requests.json")
}

fn ledger_path(state: &Path) -> PathBuf {
    state.join("requests_ledger.json")
}

/// Принятый запрос → прогон из ограниченного кеша совместимости. Устойчивая
/// идентичность хранится отдельно и не теряется при вытеснении кеша.
pub fn request_run(state: &Path, request_id: &str) -> Result<Option<String>, CtlError> {
    let entries = load_requests(state)?;
    Ok(entries
        .into_iter()
        .rev()
        .find(|entry| entry.id == request_id)
        .map(|entry| entry.run))
}

/// Полная связь запроса с прогоном и исходным намерением из устойчивого журнала.
pub fn request_binding(state: &Path, request_id: &str) -> Result<Option<RequestBinding>, CtlError> {
    if let Some(entry) = load_ledger(state)?
        .into_iter()
        .find(|entry| entry.id == request_id)
    {
        return Ok(Some(entry));
    }
    Ok(load_requests(state)?
        .into_iter()
        .rev()
        .find(|entry| entry.id == request_id))
}

/// Связь только из устойчивого журнала (без кеша совместимости).
pub fn ledger_binding(state: &Path, request_id: &str) -> Result<Option<RequestBinding>, CtlError> {
    Ok(load_ledger(state)?
        .into_iter()
        .find(|entry| entry.id == request_id))
}

/// Обратная сторона тождества: какой запрос уже владеет номером прогона.
pub fn request_for_run(state: &Path, run_id: &str) -> Result<Option<RequestBinding>, CtlError> {
    let mut found: Option<RequestBinding> = None;
    for entry in load_ledger(state)? {
        if entry.run != run_id {
            continue;
        }
        if found
            .as_ref()
            .is_some_and(|existing| existing.id != entry.id)
        {
            return Err(CtlError::Other(format!(
                "run_request_conflict: run {run_id} is bound to several requests"
            )));
        }
        found = Some(entry);
    }
    if found.is_none() {
        for entry in load_requests(state)? {
            if entry.run != run_id {
                continue;
            }
            if found
                .as_ref()
                .is_some_and(|existing| existing.id != entry.id)
            {
                return Err(CtlError::Other(format!(
                    "run_request_conflict: run {run_id} is bound to several requests"
                )));
            }
            found = Some(entry);
        }
    }
    Ok(found)
}

fn current_target_for_run(
    state: &Path,
    request_id: &str,
    run_id: &str,
) -> Option<(String, String)> {
    load(state)
        .ok()
        .flatten()
        .filter(|record| record.id == run_id && record.request_id.as_deref() == Some(request_id))
        .map(|record| (record.target, record.from))
}

/// Совместимый вход для прежних вызовов: сохраняет намерение, если текущая запись
/// подтверждает тот же прогон. Повтор с тем же идентификатором и другим прогоном — ошибка.
pub fn remember_request(state: &Path, request_id: &str, run_id: &str) -> Result<(), CtlError> {
    let derived = current_target_for_run(state, request_id, run_id);
    remember_request_inner(
        state,
        request_id,
        run_id,
        derived.as_ref().map(|(target, _)| target.as_str()),
        derived.as_ref().map(|(_, hub)| hub.as_str()),
        true,
    )
}

/// Сохраняет устойчивую связь запроса, неизменного намерения и выделенного прогона до эффекта.
pub fn remember_request_with_intent(
    state: &Path,
    request_id: &str,
    run_id: &str,
    target: &str,
    hub_version: &str,
) -> Result<(), CtlError> {
    remember_request_inner(
        state,
        request_id,
        run_id,
        Some(target),
        Some(hub_version),
        false,
    )
}

fn remember_request_inner(
    state: &Path,
    request_id: &str,
    run_id: &str,
    target: Option<&str>,
    hub_version: Option<&str>,
    write_legacy_cache: bool,
) -> Result<(), CtlError> {
    fs::create_dir_all(state)?;
    let mut ledger = load_ledger(state)?;
    let cache = load_requests(state)?;
    let mut existing = ledger
        .iter()
        .find(|entry| entry.id == request_id)
        .cloned()
        .or_else(|| cache.iter().find(|entry| entry.id == request_id).cloned());
    // Оба направления: другой запрос не может занять уже выделенный номер прогона.
    for entry in ledger.iter().chain(cache.iter()) {
        if entry.id != request_id && entry.run == run_id {
            return Err(CtlError::Other(format!(
                "run_request_conflict: run {run_id} is already bound to {}",
                entry.id
            )));
        }
    }
    if let Some(record) = load(state).ok().flatten()
        && record.id == run_id
        && record.request_id.as_deref() != Some(request_id)
    {
        return Err(CtlError::Other(format!(
            "run_request_conflict: current run {run_id} belongs to another request"
        )));
    }
    let current_matches = load(state).ok().flatten().is_some_and(|record| {
        record.id == run_id && record.request_id.as_deref() == Some(request_id)
    });
    let entry = if let Some(existing) = existing.as_mut() {
        if existing.run != run_id {
            return Err(CtlError::Other(format!(
                "request_run_conflict: {request_id} is already bound to {}",
                existing.run
            )));
        }
        if let (Some(old), Some(new)) = (existing.target.as_deref(), target)
            && old != new
        {
            return Err(CtlError::Other(format!(
                "request_target_conflict: {request_id} was bound to {old}"
            )));
        }
        if existing.target.is_none() {
            existing.target = target.map(str::to_owned);
        }
        if existing.hub_version.is_none() {
            existing.hub_version = hub_version.map(str::to_owned);
        }
        existing.committed |= current_matches;
        existing.clone()
    } else {
        RequestBinding {
            id: request_id.to_owned(),
            run: run_id.to_owned(),
            target: target.map(str::to_owned),
            hub_version: hub_version.map(str::to_owned),
            committed: current_matches,
        }
    };
    // Устойчивый журнал без вытеснения: ограниченный кеш ниже не является authority.
    ledger.retain(|current| current.id != request_id);
    ledger.push(entry.clone());
    let ledger_bytes = serde_json::to_vec_pretty(&ledger)?;
    crate::fsx::write_atomic_mode(&ledger_path(state), &ledger_bytes, 0o600)?;

    if !entry.committed && !write_legacy_cache {
        // Старый бинарь читает requests.json без новых полей и принял бы одну лишь
        // резервацию за 202. Она живёт только в durable ledger до записи прогона.
        return Ok(());
    }
    let mut entries = cache;
    entries.retain(|current| current.id != request_id);
    entries.push(entry);
    if entries.len() > REQUESTS_CAP {
        let extra = entries.len() - REQUESTS_CAP;
        entries.drain(..extra);
    }
    let bytes = serde_json::to_vec_pretty(&entries)?;
    crate::fsx::write_atomic_mode(&requests_path(state), &bytes, 0o600)
}

/// Убирает только неразрешённую резервацию до появления записи прогона.
pub fn forget_request(state: &Path, request_id: &str, run_id: &str) -> Result<(), CtlError> {
    let mut ledger = load_ledger(state)?;
    let Some(entry) = ledger
        .iter()
        .find(|entry| entry.id == request_id && entry.run == run_id)
    else {
        return Ok(());
    };
    if entry.committed {
        return Err(CtlError::Other(format!(
            "request_committed: {request_id} already has run {run_id}"
        )));
    }
    ledger.retain(|entry| !(entry.id == request_id && entry.run == run_id));
    let bytes = serde_json::to_vec_pretty(&ledger)?;
    crate::fsx::write_atomic_mode(&ledger_path(state), &bytes, 0o600)
}

fn load_requests(state: &Path) -> Result<Vec<RequestBinding>, CtlError> {
    match fs::read(requests_path(state)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn load_ledger(state: &Path) -> Result<Vec<RequestBinding>, CtlError> {
    match fs::read(ledger_path(state)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn is_char_boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || at == bytes.len() || (bytes[at] & 0b1100_0000) != 0b1000_0000
}
