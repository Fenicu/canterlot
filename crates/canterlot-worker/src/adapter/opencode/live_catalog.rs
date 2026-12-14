//! Живой каталог проектных навыков OpenCode внутри действующего сервера:
//! один ограниченный `GET /api/skill?location[directory]=…` по явному открытию
//! листа, а для холодной ещё не инициализированной локации — не более одного
//! повторного чтения после связанного события; только просмотр имён. Второй
//! процесс, промпт, команды и экспериментальные ручки не используются.
//!
//! Ответ сначала целиком проверяется по форме, местоположению и файлам под
//! доверенным физическим cwd (`.opencode/skills/<id>/SKILL.md`, без ссылок,
//! жёстких ссылок и псевдонимов), затем наружу выходят только имена с
//! непрозрачными ключами снимка. Файловая проверка идёт в фоновой задаче;
//! насос событий её не ждёт.
//!
//! Снимок привязан к экземпляру процесса (pid + start_ticks), эпохе запуска,
//! исполнению и поколению, родной сессии и каноническому физическому cwd.
//! Событие `skill.updated` считается доказательством инициализации только при
//! точном совпадении `location.directory`. Пустой ответ неинициализированной
//! локации не становится «готово пусто»: ожидается связанное событие и
//! повторное чтение, а уже инициализированная локация не требует нового
//! события. Любое обесценивание отзывает ручку и отменяет задачу.

use crate::adapter::opencode::http::{Http, HttpError};
use crate::adapter::{SessionCatalogGuard, SessionCatalogHandle, session_catalog_refusal};
use canterlot_proto::limits::{
    MAX_SESSION_CATALOG_ENTRIES, MAX_SESSION_CATALOG_REPLY_BYTES, valid_session_catalog_name,
};
use canterlot_proto::worker::v1::{
    RequestSessionCatalog, SessionCatalogEntry, SessionCatalogEntryKind, SessionCatalogReply,
    SessionCatalogStatus,
};
use prost::Message as _;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tokio::{
    sync::{Notify, mpsc},
    time::Instant,
};
use uuid::Uuid;

/// Единственная подтверждённая версия живого процесса для каталога OpenCode.
pub const CATALOG_VERSION_TRIPLE: (u32, u32, u32) = (2, 4, 6);
pub const CATALOG_VERSION_LABEL: &str = "2.4.6";
/// Потолок тела ответа `/api/skill` в байтах до разбора: экранирование
/// и огромные значения не обходятся целиком.
const MAX_SKILL_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_PATH_BYTES: usize = 2048;
const PROJECT_SKILLS_SUBDIR: &str = ".opencode/skills";

type AttemptReceiver = mpsc::Receiver<CatalogAttempt>;

/// Привязка запроса к моменту открытия; пути и сессия в `Debug` не выходят.
#[derive(Clone, PartialEq, Eq)]
pub struct CatalogToken {
    process_seq: u64,
    epoch: u64,
    execution: Uuid,
    generation: u64,
    session: String,
    cwd: PathBuf,
    pid: u32,
    start_ticks: u64,
}

impl std::fmt::Debug for CatalogToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogToken")
            .field("process_seq", &self.process_seq)
            .field("epoch", &self.epoch)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl CatalogToken {
    pub fn matches_live_process(&self, live: (u32, u64), session: &str) -> bool {
        let (pid, start_ticks) = live;
        self.pid != 0
            && self.start_ticks != 0
            && self.pid == pid
            && self.start_ticks == start_ticks
            && self.session == session
    }
}

/// Доказанные факты запуска, к которым привязывается снимок каталога.
pub struct CatalogStart {
    pub execution_id: Uuid,
    pub generation: u64,
    pub session: String,
    pub workdir: PathBuf,
    pub pid: u32,
    pub start_ticks: u64,
    pub version: Option<String>,
    pub primary: bool,
}

struct PendingCatalog {
    request: RequestSessionCatalog,
    token: CatalogToken,
    deadline: Instant,
    sender: Option<tokio::sync::oneshot::Sender<SessionCatalogReply>>,
    receiver: AttemptReceiver,
    init_notify: Arc<Notify>,
    done_notify: Arc<Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

enum CatalogAttempt {
    Ready { names: Vec<String>, revision: u64 },
    Unavailable,
    Busy,
}

struct ParsedCatalog {
    any_rows: bool,
    names: Vec<String>,
}

/// Состояние живого каталога одного адаптера OpenCode. Только память.
pub struct LiveCatalog {
    pending: Option<PendingCatalog>,
    epoch: u64,
    process_seq: u64,
    execution: Option<(Uuid, u64)>,
    session: Option<String>,
    pid: u32,
    start_ticks: u64,
    cwd: Option<PathBuf>,
    version: Option<String>,
    primary: bool,
    initialized: Arc<AtomicBool>,
    /// Ревизия источника для текущей локации: растёт на каждый связанный
    /// `skill.updated`; готовый ответ с прежней ревизией не принимается.
    revision: Arc<AtomicU64>,
    guard: Option<Arc<SessionCatalogGuard>>,
}

impl Default for LiveCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveCatalog {
    pub fn new() -> Self {
        Self {
            pending: None,
            epoch: 0,
            process_seq: 0,
            execution: None,
            session: None,
            pid: 0,
            start_ticks: 0,
            cwd: None,
            version: None,
            primary: false,
            initialized: Arc::new(AtomicBool::new(false)),
            revision: Arc::new(AtomicU64::new(0)),
            guard: None,
        }
    }

    pub fn note_started(&mut self, start: CatalogStart) {
        if self.pid != 0 && (self.pid != start.pid || self.start_ticks != start.start_ticks) {
            self.process_seq = self.process_seq.saturating_add(1);
            self.epoch = self.epoch.saturating_add(1);
        }
        self.execution = Some((start.execution_id, start.generation));
        self.session = Some(start.session);
        self.pid = start.pid;
        self.start_ticks = start.start_ticks;
        self.cwd = canonical_trusted(&start.workdir);
        self.version = start.version;
        self.primary = start.primary;
        if self.pending.is_none() {
            self.initialized = Arc::new(AtomicBool::new(false));
            self.revision = Arc::new(AtomicU64::new(0));
        }
    }

    pub fn reset_process(&mut self) {
        self.process_seq = self.process_seq.saturating_add(1);
        self.epoch = self.epoch.saturating_add(1);
        self.execution = None;
        self.session = None;
        self.pid = 0;
        self.start_ticks = 0;
        self.cwd = None;
        self.version = None;
        self.primary = false;
        self.abort(SessionCatalogStatus::Unavailable);
        self.initialized = Arc::new(AtomicBool::new(false));
        self.revision = Arc::new(AtomicU64::new(0));
    }

    pub fn execution(&self) -> Option<(Uuid, u64)> {
        self.execution
    }

    pub fn is_active(&self) -> bool {
        self.pending.is_some()
    }

    pub fn current_token(&self) -> Option<CatalogToken> {
        if self.version.as_deref() != Some(CATALOG_VERSION_LABEL)
            || !self.primary
            || self.pid == 0
            || self.start_ticks == 0
        {
            return None;
        }
        let (execution, generation) = self.execution?;
        Some(CatalogToken {
            process_seq: self.process_seq,
            epoch: self.epoch,
            execution,
            generation,
            session: self.session.clone()?,
            cwd: self.cwd.clone()?,
            pid: self.pid,
            start_ticks: self.start_ticks,
        })
    }

    pub fn clear_snapshot(&mut self) {
        if let Some(guard) = self.guard.take() {
            guard.revoke();
        }
    }

    pub fn reap_stale(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        if pending
            .sender
            .as_ref()
            .is_none_or(|sender| sender.is_closed())
        {
            self.clear_snapshot();
            if let Some(mut pending) = self.pending.take()
                && let Some(task) = pending.task.take()
            {
                task.abort();
            }
        } else if Instant::now() >= pending.deadline {
            self.abort(SessionCatalogStatus::Busy);
        }
    }

    pub fn begin(
        &mut self,
        request: RequestSessionCatalog,
        token: CatalogToken,
        http: Http,
        timeout: std::time::Duration,
    ) -> Result<SessionCatalogHandle, SessionCatalogStatus> {
        use SessionCatalogStatus::{Busy, Unavailable};
        self.reap_stale();
        if self.is_active() {
            return Err(Busy);
        }
        let execution_matches = self.execution.is_some_and(|(execution, generation)| {
            request.execution_id == execution.to_string()
                && request.execution_generation == generation
                && generation != 0
                && token.execution == execution
                && token.generation == generation
        });
        if !request_shape_ok(&request) || !execution_matches {
            return Err(Unavailable);
        }
        self.clear_snapshot();
        let deadline = Instant::now() + timeout;
        let (handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        self.guard = Some(guard);
        let (tx, rx) = mpsc::channel(1);
        let init_notify = Arc::new(Notify::new());
        let done_notify = Arc::new(Notify::new());
        let initialized = self.initialized.clone();
        let revision = self.revision.clone();
        let cwd = token.cwd.clone();
        let task_init = init_notify.clone();
        let task_done = done_notify.clone();
        let task = tokio::spawn(async move {
            let attempt =
                fetch_attempt(http, cwd, initialized, revision, task_init, deadline).await;
            let _ = tx.send(attempt).await;
            task_done.notify_one();
        });
        self.pending = Some(PendingCatalog {
            request,
            token,
            deadline,
            sender: Some(sender),
            receiver: rx,
            init_notify,
            done_notify,
            task: Some(task),
        });
        Ok(handle)
    }

    pub fn abort(&mut self, status: SessionCatalogStatus) {
        self.clear_snapshot();
        if let Some(mut pending) = self.pending.take() {
            if let Some(task) = pending.task.take() {
                task.abort();
            }
            if let Some(sender) = pending.sender.take() {
                let _ = sender.send(session_catalog_refusal(pending.request, status));
            }
        }
    }

    pub fn invalidate(&mut self, status: SessionCatalogStatus) {
        self.epoch = self.epoch.saturating_add(1);
        self.abort(status);
    }

    pub fn done_notify(&self) -> Option<Arc<Notify>> {
        self.pending
            .as_ref()
            .map(|pending| pending.done_notify.clone())
    }

    /// Связанное событие `skill.updated` для точного каталога текущей сессии.
    /// Несвязанное событие не доказывает инициализацию и ничего не меняет.
    pub fn note_skill_updated(&mut self, event: &Value) -> bool {
        if event.get("type").and_then(Value::as_str) != Some("skill.updated") {
            return false;
        }
        let Some(directory) = event.pointer("/location/directory").and_then(Value::as_str) else {
            return false;
        };
        let matches = self
            .cwd
            .as_deref()
            .and_then(Path::to_str)
            .is_some_and(|cwd| cwd == directory);
        if !matches {
            return false;
        }
        // Ревизия растёт до пробуждения: готовый ответ с прежней ревизией
        // не переживает обновление источника, а ожидание инициализации
        // продолжает связанное повторное чтение.
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.initialized.store(true, Ordering::SeqCst);
        if let Some(pending) = &self.pending {
            pending.init_notify.notify_one();
        } else {
            self.clear_snapshot();
        }
        true
    }

    pub fn settle(
        &mut self,
        current: Option<&CatalogToken>,
        live: Option<(u32, u64)>,
        session: Option<&str>,
        busy: bool,
    ) {
        let now = Instant::now();
        let closed = self.pending.as_ref().is_some_and(|pending| {
            pending
                .sender
                .as_ref()
                .is_none_or(|sender| sender.is_closed())
        });
        if closed {
            self.clear_snapshot();
            if let Some(mut pending) = self.pending.take()
                && let Some(task) = pending.task.take()
            {
                task.abort();
            }
            return;
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline)
        {
            self.abort(SessionCatalogStatus::Busy);
            return;
        }
        let attempt = {
            let Some(pending) = self.pending.as_mut() else {
                return;
            };
            match pending.receiver.try_recv() {
                Ok(attempt) => attempt,
                Err(mpsc::error::TryRecvError::Empty) => return,
                Err(mpsc::error::TryRecvError::Disconnected) => CatalogAttempt::Unavailable,
            }
        };
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        drop(pending.task.take());
        let Some(sender) = pending.sender.take() else {
            return;
        };
        let binding = match (current, live, session) {
            (Some(current), Some(live), Some(session)) => Some((current, live, session)),
            _ => None,
        };
        let token_matches = binding.is_some_and(|(current, live, session)| {
            current == &pending.token && pending.token.matches_live_process(live, session)
        });
        let stale = now >= pending.deadline || busy;
        if token_matches && !stale {
            let reply = reply_from_attempt(
                pending.request.clone(),
                attempt,
                self.revision.load(Ordering::SeqCst),
            );
            if sender.send(reply).is_err() {
                self.clear_snapshot();
            }
        } else {
            let same_process = binding.is_some_and(|(current, live, session)| {
                current.process_seq == pending.token.process_seq
                    && pending.token.matches_live_process(live, session)
            });
            let status = match attempt {
                CatalogAttempt::Unavailable if !stale && !same_process => {
                    SessionCatalogStatus::Unavailable
                }
                _ if same_process => SessionCatalogStatus::Busy,
                _ => SessionCatalogStatus::Unavailable,
            };
            let _ = sender.send(session_catalog_refusal(pending.request, status));
        }
    }
}

async fn fetch_attempt(
    http: Http,
    cwd: PathBuf,
    initialized: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    init_notify: Arc<Notify>,
    deadline: Instant,
) -> CatalogAttempt {
    let was_initialized = initialized.load(Ordering::SeqCst);
    let first_revision = revision.load(Ordering::SeqCst);
    let first = fetch_once(&http, &cwd, deadline).await;
    match first {
        FetchOnce::Failed => CatalogAttempt::Unavailable,
        FetchOnce::TimedOut => CatalogAttempt::Busy,
        FetchOnce::Parsed(parsed) => {
            if parsed.any_rows {
                initialized.store(true, Ordering::SeqCst);
                return CatalogAttempt::Ready {
                    names: parsed.names,
                    revision: first_revision,
                };
            }
            if was_initialized {
                return CatalogAttempt::Ready {
                    names: Vec::new(),
                    revision: first_revision,
                };
            }
            // Первый ответ пустой и локация ещё не была инициализирована:
            // ждём связанное событие и читаем заново, не выдавая Ready-пусто.
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return CatalogAttempt::Busy;
            }
            if !initialized.load(Ordering::SeqCst) {
                let waited = tokio::time::timeout_at(deadline, init_notify.notified()).await;
                if waited.is_err() {
                    return CatalogAttempt::Busy;
                }
            }
            // Событие могло прийти во время первого чтения: фиксируем новую
            // ревизию перед единственным повторным чтением, не сбрасывая
            // доказанную инициализацию.
            let second_revision = revision.load(Ordering::SeqCst);
            let second = fetch_once(&http, &cwd, deadline).await;
            match second {
                FetchOnce::Failed => CatalogAttempt::Unavailable,
                FetchOnce::TimedOut => CatalogAttempt::Busy,
                FetchOnce::Parsed(parsed) => {
                    initialized.store(true, Ordering::SeqCst);
                    CatalogAttempt::Ready {
                        names: parsed.names,
                        revision: second_revision,
                    }
                }
            }
        }
    }
}

enum FetchOnce {
    Parsed(ParsedCatalog),
    Failed,
    TimedOut,
}

async fn fetch_once(http: &Http, cwd: &Path, deadline: Instant) -> FetchOnce {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return FetchOnce::TimedOut;
    }
    let Some(path) = catalog_path(cwd) else {
        return FetchOnce::Failed;
    };
    let reply = match http
        .get_bounded(&path, remaining, MAX_SKILL_RESPONSE_BYTES)
        .await
    {
        Ok((reply, _)) => reply,
        Err(HttpError::Lost) => {
            return if Instant::now() >= deadline {
                FetchOnce::TimedOut
            } else {
                FetchOnce::Failed
            };
        }
        Err(_) => return FetchOnce::Failed,
    };
    let cwd = cwd.to_path_buf();
    match tokio::task::spawn_blocking(move || project_catalog_response(&cwd, &reply)).await {
        Ok(Ok(parsed)) => FetchOnce::Parsed(parsed),
        _ => FetchOnce::Failed,
    }
}

fn catalog_path(cwd: &Path) -> Option<String> {
    let cwd_text = cwd.to_str()?;
    if cwd_text.is_empty() || cwd_text.len() > MAX_PATH_BYTES || !clean_absolute(cwd_text) {
        return None;
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("location[directory]", cwd_text)
        .finish();
    Some(format!("/api/skill?{query}"))
}

fn reply_from_attempt(
    request: RequestSessionCatalog,
    attempt: CatalogAttempt,
    current_revision: u64,
) -> SessionCatalogReply {
    let names = match attempt {
        CatalogAttempt::Ready { names, revision } if revision == current_revision => names,
        CatalogAttempt::Ready { .. } => {
            return session_catalog_refusal(request, SessionCatalogStatus::Busy);
        }
        CatalogAttempt::Unavailable => {
            return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
        }
        CatalogAttempt::Busy => {
            return session_catalog_refusal(request, SessionCatalogStatus::Busy);
        }
    };
    if names.len() > MAX_SESSION_CATALOG_ENTRIES {
        return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
    }
    let mut seen = HashSet::new();
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        if !valid_session_catalog_name(&name) || !seen.insert(name.to_lowercase()) {
            return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
        }
        entries.push(SessionCatalogEntry {
            selection_id: Uuid::now_v7().to_string(),
            kind: SessionCatalogEntryKind::OpencodeProjectSkill as i32,
            name,
        });
    }
    let reply = SessionCatalogReply {
        request: Some(request),
        status: SessionCatalogStatus::Ready as i32,
        snapshot_id: Uuid::now_v7().to_string(),
        entries,
    };
    if reply.encoded_len() > MAX_SESSION_CATALOG_REPLY_BYTES {
        return reply
            .request
            .map(|request| session_catalog_refusal(request, SessionCatalogStatus::Unavailable))
            .unwrap_or(SessionCatalogReply {
                request: None,
                status: SessionCatalogStatus::Unavailable as i32,
                snapshot_id: String::new(),
                entries: Vec::new(),
            });
    }
    reply
}

/// Полная проверка ответа `/api/skill` до фильтрации и проекция только
/// проверенных проектных имён. Ошибка любой строки, неверное эхо локации,
/// ссылка/жёсткая ссылка/подмена в проектном пути — `Unavailable` целиком.
fn project_catalog_response(cwd: &Path, reply: &Value) -> Result<ParsedCatalog, ()> {
    let cwd_text = cwd.to_str().ok_or(())?;
    if cwd_text.is_empty() || cwd_text.len() > MAX_PATH_BYTES || !clean_absolute(cwd_text) {
        return Err(());
    }
    let root = crate::machine::nofollow::open_dir(cwd).map_err(|_| ())?;

    let fields = reply.as_object().ok_or(())?;
    if fields.len() != 2 || !fields.contains_key("location") || !fields.contains_key("data") {
        return Err(());
    }
    let location = fields
        .get("location")
        .and_then(Value::as_object)
        .ok_or(())?;
    if location.len() != 1 || location.get("directory").and_then(Value::as_str) != Some(cwd_text) {
        return Err(());
    }
    let data = fields.get("data").and_then(Value::as_array).ok_or(())?;
    if data.len() > MAX_SESSION_CATALOG_ENTRIES {
        return Err(());
    }

    let mut rows = Vec::with_capacity(data.len());
    for item in data {
        rows.push(parse_row(item)?);
    }

    let mut name_counts: HashMap<String, usize> = HashMap::new();
    let mut ids = HashSet::new();
    for row in &rows {
        if !ids.insert(row.id.clone()) {
            return Err(());
        }
        *name_counts.entry(row.name.to_lowercase()).or_insert(0) += 1;
    }

    let prefix = if cwd_text == "/" {
        format!("/{PROJECT_SKILLS_SUBDIR}/")
    } else {
        format!("{cwd_text}/{PROJECT_SKILLS_SUBDIR}/")
    };
    let mut names = Vec::new();
    for row in &rows {
        let Some(rest) = row.path.strip_prefix(&prefix) else {
            continue;
        };
        if !clean_absolute(&row.path) {
            return Err(());
        }
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 2 || parts[1] != "SKILL.md" || parts[0] != row.id {
            return Err(());
        }
        let dir = parts[0];
        if !valid_session_catalog_name(dir) || !valid_session_catalog_name(&row.name) {
            return Err(());
        }
        if name_counts
            .get(&row.name.to_lowercase())
            .copied()
            .unwrap_or(0)
            != 1
        {
            continue;
        }
        verify_file(
            &root,
            &[
                ".opencode".to_owned(),
                "skills".to_owned(),
                dir.to_owned(),
                "SKILL.md".to_owned(),
            ],
        )?;
        names.push(row.name.clone());
    }
    Ok(ParsedCatalog {
        any_rows: !rows.is_empty(),
        names,
    })
}

struct Row {
    id: String,
    name: String,
    path: String,
}

fn parse_row(value: &Value) -> Result<Row, ()> {
    let fields: &Map<String, Value> = value.as_object().ok_or(())?;
    if fields.len() < 5
        || fields.len() > 6
        || fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "id" | "name" | "description" | "path" | "content" | "autoinvoke"
            )
        })
        || !fields.contains_key("id")
        || !fields.contains_key("name")
        || !fields.contains_key("description")
        || !fields.contains_key("path")
        || !fields.contains_key("content")
    {
        return Err(());
    }
    let _description = required_str(fields, "description")?;
    let _content = required_str(fields, "content")?;
    if let Some(autoinvoke) = fields.get("autoinvoke")
        && !autoinvoke.is_boolean()
    {
        return Err(());
    }
    let id = required_str(fields, "id")?;
    let name = required_str(fields, "name")?;
    let path = required_str(fields, "path")?;
    if id.is_empty()
        || name.is_empty()
        || id.len() > MAX_PATH_BYTES
        || name.len() > MAX_PATH_BYTES
        || id.chars().any(char::is_control)
        || name.chars().any(char::is_control)
        || path.len() > MAX_PATH_BYTES
        || path.is_empty()
        || path.chars().any(char::is_control)
    {
        return Err(());
    }
    Ok(Row {
        id: id.to_owned(),
        name: name.to_owned(),
        path: path.to_owned(),
    })
}

fn required_str<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<&'a str, ()> {
    let text = fields.get(key).and_then(Value::as_str).ok_or(())?;
    if text.len() > MAX_SKILL_RESPONSE_BYTES {
        return Err(());
    }
    Ok(text)
}

/// Форма запроса от хаба: харнесс OpenCode и канонические непустые UUID.
fn request_shape_ok(request: &RequestSessionCatalog) -> bool {
    request.harness == "opencode"
        && canonical_uuid(&request.request_id)
        && canonical_uuid(&request.conversation_id)
        && canonical_uuid(&request.execution_id)
        && request.execution_generation != 0
}

pub fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|parsed| parsed != Uuid::nil() && parsed.to_string() == text)
}

/// Живая идентичность прямого процесса из `/proc`: номер и время старта
/// совпадают, процесс не зомби.
pub fn live_process_identity(pid: u32, start_ticks: u64) -> Option<(u32, u64)> {
    if pid == 0 || start_ticks == 0 {
        return None;
    }
    let live = crate::containment::stat(pid).ok()?;
    (!live.zombie && live.member.pid == pid && live.member.start_ticks == start_ticks)
        .then_some((pid, start_ticks))
}

fn canonical_trusted(workdir: &Path) -> Option<PathBuf> {
    let canonical = workdir.canonicalize().ok()?;
    let text = canonical.to_str()?;
    (clean_absolute(text) && canonical.is_dir()).then_some(canonical)
}

fn clean_absolute(text: &str) -> bool {
    if !text.starts_with('/')
        || text.contains('\\')
        || text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    if text == "/" {
        return true;
    }
    !text.ends_with('/')
        && text
            .split('/')
            .skip(1)
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn open_dir_at(parent: &OwnedFd, name: &str) -> Option<OwnedFd> {
    let fd = rustix::fs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let kind = FileType::from_raw_mode(rustix::fs::fstat(&fd).ok()?.st_mode);
    (kind == FileType::Directory).then_some(fd)
}

fn regular_single_link(stat: &rustix::fs::Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1
}

fn identity(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev, stat.st_ino)
}

fn verify_file(root: &OwnedFd, components: &[String]) -> Result<(), ()> {
    let (file, dirs) = components.split_last().ok_or(())?;
    let mut stack: Vec<OwnedFd> = Vec::with_capacity(dirs.len());
    let mut parent = root;
    for dir in dirs {
        let fd = open_dir_at(parent, dir).ok_or(())?;
        stack.push(fd);
        parent = stack.last().expect("fd каталога только что открыт");
    }
    let before = rustix::fs::statat(parent, file, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ())?;
    if !regular_single_link(&before) {
        return Err(());
    }
    let fd = rustix::fs::openat(
        parent,
        file,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| ())?;
    let opened = rustix::fs::fstat(&fd).map_err(|_| ())?;
    if !regular_single_link(&opened) {
        return Err(());
    }
    let after = rustix::fs::statat(parent, file, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| ())?;
    if !regular_single_link(&after)
        || identity(&before) != identity(&opened)
        || identity(&after) != identity(&opened)
    {
        return Err(());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    fn body(cwd: &Path, rows: Value) -> Value {
        json!({"location": {"directory": cwd.to_str().unwrap()}, "data": rows})
    }

    fn project_row(cwd: &Path, id: &str, name: &str) -> Value {
        let dir = cwd.join(".opencode/skills").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), b"synthetic body\n").unwrap();
        json!({
            "id": id,
            "name": name,
            "description": "synthetic description",
            "path": dir.join("SKILL.md"),
            "content": "synthetic body\n",
        })
    }

    fn builtin_row() -> Value {
        json!({
            "id": "opencode",
            "name": "opencode",
            "description": "builtin synthetic",
            "path": "skill://opencode/SKILL.md",
            "content": "builtin synthetic body",
        })
    }

    #[test]
    fn real_shape_projection_keeps_only_verified_project_names() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut hidden = project_row(&cwd, "p168-dir-id", "p168-visible-name");
        hidden["autoinvoke"] = json!(false);
        let reply = body(
            &cwd,
            json!([
                builtin_row(),
                project_row(&cwd, "p168-alpha", "p168-alpha"),
                hidden,
                project_row(&cwd, "p168-dup-a", "p168-same-display"),
                project_row(&cwd, "p168-dup-b", "p168-same-display"),
            ]),
        );
        let parsed = project_catalog_response(&cwd, &reply).unwrap();
        assert!(parsed.any_rows);
        assert_eq!(parsed.names, ["p168-alpha", "p168-visible-name"]);
    }

    #[test]
    fn malformed_or_foreign_response_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let row = project_row(&cwd, "p168-alpha", "p168-alpha");

        let mut wrong_location = body(&cwd, json!([row.clone()]));
        wrong_location["location"]["directory"] = json!("/synthetic/other");
        assert!(project_catalog_response(&cwd, &wrong_location).is_err());

        let mut bad_row = row.clone();
        bad_row["autoinvoke"] = json!("no");
        assert!(project_catalog_response(&cwd, &body(&cwd, json!([bad_row]))).is_err());

        let mut bad_name = row.clone();
        bad_name["name"] = json!("../escape");
        assert!(project_catalog_response(&cwd, &body(&cwd, json!([bad_name]))).is_err());

        let mut extra = row.clone();
        extra["extra"] = json!(true);
        assert!(project_catalog_response(&cwd, &body(&cwd, json!([extra]))).is_err());

        assert!(
            project_catalog_response(
                &cwd,
                &json!({"location": {"directory": cwd}, "data": [], "x": 1})
            )
            .is_err()
        );

        // Чужой/глобальный путь вне проекта не попадает в проектные имена.
        let parsed = project_catalog_response(&cwd, &body(&cwd, json!([builtin_row()]))).unwrap();
        assert!(parsed.any_rows);
        assert!(parsed.names.is_empty());
    }

    #[test]
    fn project_row_with_wrong_id_or_links_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut row = project_row(&cwd, "p168-alpha", "p168-alpha");
        row["path"] = json!(cwd.join(".opencode/skills/other/SKILL.md"));
        assert!(project_catalog_response(&cwd, &body(&cwd, json!([row]))).is_err());

        let link_dir = cwd.join(".opencode/skills/p168-link");
        std::fs::create_dir_all(&link_dir).unwrap();
        let outside = dir.path().join("outside.md");
        std::fs::write(&outside, b"outside").unwrap();
        symlink(&outside, link_dir.join("SKILL.md")).unwrap();
        let link_row = json!({
            "id": "p168-link",
            "name": "p168-link",
            "description": "synthetic",
            "path": link_dir.join("SKILL.md"),
            "content": "outside",
        });
        assert!(project_catalog_response(&cwd, &body(&cwd, json!([link_row]))).is_err());
    }

    #[test]
    fn catalog_path_encodes_location_query() {
        let path = catalog_path(Path::new("/srv/project")).unwrap();
        assert_eq!(path, "/api/skill?location%5Bdirectory%5D=%2Fsrv%2Fproject");
        assert!(catalog_path(Path::new("/srv/project space")).is_none());
    }

    fn request_for(catalog: &LiveCatalog) -> RequestSessionCatalog {
        let (execution, generation) = catalog.execution.unwrap();
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: Uuid::now_v7().to_string(),
            execution_id: execution.to_string(),
            execution_generation: generation,
            harness: "opencode".into(),
        }
    }

    fn install_pending(
        catalog: &mut LiveCatalog,
    ) -> (SessionCatalogHandle, mpsc::Sender<CatalogAttempt>) {
        let deadline = crate::adapter::catalog_deadline_after(std::time::Duration::from_secs(5));
        let (handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        let (tx, rx) = mpsc::channel(1);
        let token = catalog.current_token().unwrap();
        catalog.guard = Some(guard);
        catalog.pending = Some(PendingCatalog {
            request: request_for(catalog),
            token,
            deadline,
            sender: Some(sender),
            receiver: rx,
            init_notify: Arc::new(Notify::new()),
            done_notify: Arc::new(Notify::new()),
            task: Some(tokio::spawn(std::future::pending::<()>())),
        });
        (handle, tx)
    }

    fn started_catalog(dir: &Path) -> LiveCatalog {
        let mut catalog = LiveCatalog::new();
        catalog.note_started(CatalogStart {
            execution_id: Uuid::now_v7(),
            generation: 2,
            session: "ses_p168".into(),
            workdir: dir.to_path_buf(),
            pid: 4242,
            start_ticks: 99,
            version: Some(CATALOG_VERSION_LABEL.into()),
            primary: true,
        });
        catalog
    }

    #[tokio::test]
    async fn correlated_event_and_invalidation_preserve_strict_binding() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut catalog = started_catalog(&cwd);
        assert!(!catalog.note_skill_updated(&json!({
            "type": "skill.updated",
            "location": {"directory": "/synthetic/other"},
        })));
        assert!(!catalog.initialized.load(Ordering::SeqCst));
        assert!(catalog.note_skill_updated(&json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
        })));
        assert!(catalog.initialized.load(Ordering::SeqCst));

        let (mut handle, _tx) = install_pending(&mut catalog);
        catalog.invalidate(SessionCatalogStatus::Busy);
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(catalog.pending.is_none());

        let (mut handle, tx) = install_pending(&mut catalog);
        let token = catalog.current_token().unwrap();
        tx.send(CatalogAttempt::Ready {
            names: vec!["review".into()],
            revision: catalog.revision.load(Ordering::SeqCst),
        })
        .await
        .unwrap();
        catalog.settle(Some(&token), Some((4242, 99)), Some("ses_p168"), true);
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(reply.entries.is_empty());

        let (mut handle, _tx) = install_pending(&mut catalog);
        catalog.reset_process();
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Unavailable as i32);
        assert!(catalog.current_token().is_none());
    }

    #[tokio::test]
    async fn queued_ready_attempt_is_revoked_by_correlated_update_only() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let other = json!({
            "type": "skill.updated",
            "location": {"directory": "/synthetic/other"},
        });
        let matching = json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
        });

        let mut warm = started_catalog(&cwd);
        let (mut handle, tx) = install_pending(&mut warm);
        let token = warm.current_token().unwrap();
        let revision = warm.revision.load(Ordering::SeqCst);
        tx.send(CatalogAttempt::Ready {
            names: vec!["fresh".into()],
            revision,
        })
        .await
        .unwrap();
        assert!(!warm.note_skill_updated(&other));
        assert_eq!(warm.revision.load(Ordering::SeqCst), revision);
        warm.settle(Some(&token), Some((4242, 99)), Some("ses_p168"), false);
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "fresh");

        let mut updated = started_catalog(&cwd);
        let (mut handle, tx) = install_pending(&mut updated);
        let token = updated.current_token().unwrap();
        let revision = updated.revision.load(Ordering::SeqCst);
        tx.send(CatalogAttempt::Ready {
            names: vec!["stale".into()],
            revision,
        })
        .await
        .unwrap();
        assert!(updated.note_skill_updated(&matching));
        assert_eq!(updated.revision.load(Ordering::SeqCst), revision + 1);
        updated.settle(Some(&token), Some((4242, 99)), Some("ses_p168"), false);
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(reply.entries.is_empty());
    }

    #[tokio::test]
    async fn correlated_update_between_settlement_and_consumption_revokes_guard() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let mut catalog = started_catalog(&cwd);
        let (mut handle, tx) = install_pending(&mut catalog);
        let token = catalog.current_token().unwrap();
        tx.send(CatalogAttempt::Ready {
            names: vec!["ready".into()],
            revision: catalog.revision.load(Ordering::SeqCst),
        })
        .await
        .unwrap();
        catalog.settle(Some(&token), Some((4242, 99)), Some("ses_p168"), false);
        assert!(catalog.pending.is_none());
        assert!(catalog.note_skill_updated(&json!({
            "type": "skill.updated",
            "location": {"directory": cwd.to_str().unwrap()},
        })));
        let reply = handle.try_take().unwrap();
        assert_eq!(reply.status, SessionCatalogStatus::Busy as i32);
        assert!(reply.entries.is_empty());
    }
}
