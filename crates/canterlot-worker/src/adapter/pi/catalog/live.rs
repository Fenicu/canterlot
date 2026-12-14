//! Живой каталог проекта Pi внутри действующего RPC-процесса: один запрос
//! `get_commands` по явному открытию листа, только просмотр проектных навыков.
//!
//! Запрос не является командой запуска: `prompt` не шлётся, второй процесс не
//! поднимается, в журнал и кэш ничего не пишется. Ответ сначала проходит
//! полную структурную проверку и файловую проекцию
//! [`super::session_commands`], а наружу выходят только имена навыков вместе
//! со случайными ключами снимка. Файловую проекцию делает фоновая задача:
//! насос событий её не ждёт, а готовность доводит каналом до `next_event`.
//!
//! Привязка snapshota — токен живого процесса: номер и время старта,
//! подтверждённые текущим `/proc` (не зомби), счётчик процессов, эпоха
//! событий, родная сессия, точный физический рабочий каталог, доказанная по
//! пакету версия 1.10.0, поколение политики и экземпляр рантайма. Любое
//! расхождение к моменту ответа, ход, прерывание,
//! смена политики, сжатие, замена процесса, переподключение или срок делают
//! ответ чужим: вместо снимка уходит отказ (`Busy` при временной занятости,
//! иначе `Unavailable`), а стража ручки отзывается, чтобы уже готовый снимок
//! не пережил обесценивание.

use super::session_commands::{
    SessionCommandKind, SessionCommandsProjection, project_session_commands,
};
use crate::adapter::{SessionCatalogGuard, SessionCatalogHandle, session_catalog_refusal};
use canterlot_proto::{
    limits::valid_session_catalog_name,
    worker::v1::{
        RequestSessionCatalog, SessionCatalogEntry, SessionCatalogEntryKind, SessionCatalogReply,
        SessionCatalogStatus,
    },
};
use serde_json::Value;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;
use uuid::Uuid;

/// Единственная подтверждённая версия живого процесса для каталога Pi.
pub const CATALOG_VERSION_TRIPLE: (u32, u32, u32) = (1, 10, 0);
/// Метка той же версии из `package.json` установленного пакета.
pub const CATALOG_VERSION_LABEL: &str = "1.10.0";

/// Верхняя граница принимаемого ответа `get_commands` в байтах JSON. Ответ,
/// не влезающий сюда, проекции не проходит: сериализация обрывается сразу за
/// границей, поэтому экранирование и огромные значения не обходятся целиком.
const MAX_RPC_RESPONSE_BYTES: usize = 1024 * 1024;
/// Префикс одноразового RPC-идентификатора запроса каталога.
const RPC_ID_PREFIX: &str = "canterlot_pi_catalog_";

type ProjectionReceiver = Arc<std::sync::Mutex<mpsc::Receiver<Option<SessionCommandsProjection>>>>;

/// Привязка запроса к моменту отправки. Пути и имена сессии в `Debug` не
/// выходят: токен никуда не сериализуется и наружу не уходит.
#[derive(Clone, PartialEq, Eq)]
pub struct CatalogToken {
    process_seq: u64,
    epoch: u64,
    session: String,
    cwd: PathBuf,
    control_generation: u64,
    runtime_seq: u64,
    pid: u32,
    start_ticks: u64,
}

impl std::fmt::Debug for CatalogToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogToken")
            .field("process_seq", &self.process_seq)
            .field("epoch", &self.epoch)
            .field("control_generation", &self.control_generation)
            .field("runtime_seq", &self.runtime_seq)
            .finish_non_exhaustive()
    }
}

impl CatalogToken {
    /// Внутренняя строка токена для проекции: только числа, без путей.
    fn token_string(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.process_seq, self.epoch, self.control_generation, self.runtime_seq
        )
    }

    /// Тот же подтверждённый ядром процесс и та же родная сессия: номер и
    /// время старта сверяются с живой идентичностью, а файл сессии — с
    /// текущим переводчиком.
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

/// Запрос ушёл Pi и ждёт ответ с точным RPC-идентификатором.
pub struct PendingCatalog {
    rpc_id: String,
    request: RequestSessionCatalog,
    token: CatalogToken,
    deadline: Instant,
    sender: oneshot::Sender<SessionCatalogReply>,
}

/// Ответ получен, фоновая проекция ещё проверяет файлы. Готовность приходит
/// уведомлением, а итог забирает один `settle`: насос событий не спит и не
/// блокируется на файлах, а сообщение канала никто не теряет в чужой ветке.
pub struct InflightCatalog {
    request: RequestSessionCatalog,
    token: CatalogToken,
    deadline: Instant,
    sender: Option<oneshot::Sender<SessionCatalogReply>>,
    receiver: ProjectionReceiver,
    notify: Arc<Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// Состояние живого каталога одного адаптера Pi. Все поля — только в памяти
/// процесса сопровождения; на диск и в журнал ничего не пишется.
#[derive(Default)]
pub struct LiveCatalog {
    pending: Option<PendingCatalog>,
    inflight: Option<InflightCatalog>,
    epoch: u64,
    process_seq: u64,
    rpc_counter: u64,
    /// Привязка исполнения из `StartSpec`: без неё запрос некому сверить.
    execution: Option<(Uuid, u64)>,
    /// Родная сессия живого процесса (файл из `Started`): пути наружу нет.
    session: Option<String>,
    /// Идентичность прямого процесса: номер и время старта.
    pid: u32,
    start_ticks: u64,
    /// Канонический доверенный рабочий каталог запуска.
    cwd: Option<PathBuf>,
    /// Доказанная версия пакета ровно 1.10.0; у прочих версий каталога нет.
    version: Option<String>,
    /// Запуск — первичный основной чат: не форк, не боковой, не изолированный.
    primary: bool,
    /// Стража текущего снимка: отзывается при обесценивании.
    guard: Option<Arc<SessionCatalogGuard>>,
}

impl LiveCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Факты успешного запуска живого процесса. Каталог доверенным становится
    /// только канонизацией рабочего каталога запуска `StartSpec`, а не строкой
    /// из ответа Pi: совпадение пути ответа сверяется с этим доверенным видом
    /// внутри проекции. Версию доказывает `package.json` установленного пакета.
    pub fn note_started(&mut self, start: CatalogStart) {
        self.execution = Some((start.execution_id, start.generation));
        self.session = Some(start.session);
        self.pid = start.pid;
        self.start_ticks = start.start_ticks;
        self.cwd = canonical_trusted(&start.workdir);
        self.version = start.version;
        self.primary = start.primary;
    }

    /// Процесс заменён или умер: прежняя привязка не воскреснет даже при тех же
    /// сессии и каталоге — счётчик процессов уже сдвинулся.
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
    }

    /// Токен живого процесса при текущих политике и экземпляре рантайма.
    /// Нет точной версии, сессии, идентичности процесса или доверенного
    /// каталога — токена нет.
    pub fn current_token(&self, control_generation: u64, runtime_seq: u64) -> Option<CatalogToken> {
        if self.version.as_deref() != Some(CATALOG_VERSION_LABEL)
            || !self.primary
            || self.pid == 0
            || self.start_ticks == 0
        {
            return None;
        }
        Some(CatalogToken {
            process_seq: self.process_seq,
            epoch: self.epoch,
            session: self.session.clone()?,
            cwd: self.cwd.clone()?,
            control_generation,
            runtime_seq,
            pid: self.pid,
            start_ticks: self.start_ticks,
        })
    }

    /// Привязка исполнения из запуска для сверки запроса.
    pub fn execution(&self) -> Option<(Uuid, u64)> {
        self.execution
    }

    /// Идёт ли запрос каталога (отправлен или на фоновой проекции).
    pub fn is_active(&self) -> bool {
        self.pending.is_some() || self.inflight.is_some()
    }

    /// Снять старый снимок: стража отзывается, чтобы готовый, но ещё не
    /// забранный ответ права не сохранил.
    pub fn clear_snapshot(&mut self) {
        if let Some(guard) = self.guard.take() {
            guard.revoke();
        }
    }

    /// Убрать закрытые и просроченные запросы до решения о занятости:
    /// брошенная ручка и вышедший срок освобождают место, а живой запрос
    /// остаётся нетронутым. Вызывается явным открытием и перед `begin`.
    pub fn reap_stale(&mut self) {
        use SessionCatalogStatus::Busy;
        self.discard_finished();
        let now = Instant::now();
        let pending_closed = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.sender.is_closed());
        let pending_expired = self
            .pending
            .as_ref()
            .is_some_and(|pending| now >= pending.deadline);
        if pending_closed {
            self.clear_snapshot();
            self.pending = None;
        } else if pending_expired {
            self.abort(Busy);
        }
        let stale = self.inflight.as_ref().is_some_and(|inflight| {
            inflight
                .sender
                .as_ref()
                .is_some_and(|sender| sender.is_closed() || now >= inflight.deadline)
        });
        if stale {
            self.abort(Busy);
            self.discard_finished();
        }
    }

    /// Принять запрос: синхронно, без ожидания. Возвращает RPC-идентификатор
    /// для записи кадра наружу; вызывающий пишет кадр и при ошибке записи
    /// зовёт [`Self::fail_write`]. Уже идущий запрос второй не вытесняет.
    pub fn begin(
        &mut self,
        request: RequestSessionCatalog,
        token: CatalogToken,
        timeout: std::time::Duration,
    ) -> Result<(String, SessionCatalogHandle), SessionCatalogStatus> {
        use SessionCatalogStatus::{Busy, Unavailable};
        self.reap_stale();
        if self.is_active() {
            return Err(Busy);
        }
        if !request_shape_ok(&request)
            || self.execution.is_none_or(|(execution, generation)| {
                request.execution_id != execution.to_string()
                    || request.execution_generation != generation
                    || generation == 0
            })
        {
            return Err(Unavailable);
        }
        self.clear_snapshot();
        let deadline = Instant::now() + timeout;
        let (handle, sender, guard) = SessionCatalogHandle::pending(deadline);
        self.guard = Some(guard);
        self.rpc_counter = self.rpc_counter.saturating_add(1);
        let rpc_id = format!("{RPC_ID_PREFIX}{}", self.rpc_counter);
        self.pending = Some(PendingCatalog {
            rpc_id: rpc_id.clone(),
            request,
            token,
            deadline,
            sender,
        });
        Ok((rpc_id, handle))
    }

    /// Запись ушла в буфер канала, но отправиться не смогла: запрос забывается
    /// молча, ответ по нему не публикуется никому.
    pub fn fail_write(&mut self) {
        self.clear_snapshot();
        self.pending = None;
    }

    /// Отказ всем активным ожиданиям и отзыв стражи. Фоновая задача уже
    /// запущенной проекции остаётся отслеженной до конца: место снимка она
    /// больше не держит, а её итог никто не заберёт.
    pub fn abort(&mut self, status: SessionCatalogStatus) {
        self.clear_snapshot();
        if let Some(pending) = self.pending.take() {
            let _ = pending
                .sender
                .send(session_catalog_refusal(pending.request, status));
        }
        if let Some(inflight) = self.inflight.as_mut() {
            if let Some(task) = &inflight.task {
                task.abort();
            }
            if let Some(sender) = inflight.sender.take() {
                let _ = sender.send(session_catalog_refusal(inflight.request.clone(), status));
            }
        }
    }

    /// Событие внутри того же процесса обесценило запрос: ответ больше не
    /// доказывает свежесть, ручка получает временный отказ.
    pub fn invalidate(&mut self, status: SessionCatalogStatus) {
        self.epoch = self.epoch.saturating_add(1);
        self.abort(status);
    }

    /// Кадр ответа каталога? Идентификатор обязан совпасть с отправленным:
    /// поздний, чужой или продублированный кадр запрос не завершает и не
    /// публикует, а совпавший по форме с ошибкой вместо него — отказ.
    pub fn take_response(&mut self, frame: &Value) -> bool {
        let Some(frame_id) = frame.get("id").and_then(Value::as_str) else {
            return false;
        };
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.rpc_id != frame_id)
        {
            return false;
        }
        if !response_shape_ok(frame) || !frame_within_limit(frame) {
            self.abort(SessionCatalogStatus::Unavailable);
            return true;
        }
        let pending = self.pending.take().expect("pending checked above");
        let cwd = pending.token.cwd.clone();
        let token_string = pending.token.token_string();
        let frame = frame.clone();
        let (tx, rx) = mpsc::channel(1);
        let notify = Arc::new(Notify::new());
        let task_notify = notify.clone();
        let task = tokio::task::spawn_blocking(move || {
            let projection = project_session_commands(&cwd, &frame, &token_string);
            let _ = tx.blocking_send(Some(projection));
            task_notify.notify_one();
        });
        self.inflight = Some(InflightCatalog {
            request: pending.request,
            token: pending.token,
            deadline: pending.deadline,
            sender: Some(pending.sender),
            receiver: Arc::new(std::sync::Mutex::new(rx)),
            notify,
            task: Some(task),
        });
        true
    }

    /// Уведомление готовности фоновой проекции для ожидания насоса событий.
    /// Пробуждение ничего не забирает: итог читает только `settle`.
    pub fn projection_notify(&self) -> Option<Arc<Notify>> {
        self.inflight
            .as_ref()
            .map(|inflight| inflight.notify.clone())
    }

    /// Ответ уже отдан или отменён, ждать больше некого: место не держится
    /// даже за задачей, которая ещё завершает свою проекцию.
    pub fn discard_finished(&mut self) {
        if self
            .inflight
            .as_ref()
            .is_some_and(|inflight| inflight.sender.is_none())
            && let Some(mut inflight) = self.inflight.take()
            && let Some(task) = inflight.task.take()
        {
            task.abort();
        }
    }

    /// Опрос сроков и готовой проекции: вызывается синхронно из насоса
    /// событий. Срок, токен, подтверждённая ядром идентичность процесса,
    /// родная сессия и простой проверяются в момент завершения, а не запроса:
    /// готовая проекция после срока, при мёртвом процессе или живом ходе не
    /// уходит, вместо неё отказ.
    pub fn settle(
        &mut self,
        current: Option<&CatalogToken>,
        live: Option<(u32, u64)>,
        session: Option<&str>,
        busy: bool,
    ) {
        let now = Instant::now();
        if let Some(pending) = &self.pending {
            if pending.sender.is_closed() {
                self.fail_write();
            } else if now >= pending.deadline {
                self.abort(SessionCatalogStatus::Busy);
                return;
            }
        }
        let ready = {
            let Some(inflight) = self.inflight.as_mut() else {
                return;
            };
            if let Some(sender) = &inflight.sender
                && sender.is_closed()
            {
                if let Some(task) = &inflight.task {
                    task.abort();
                }
                inflight.sender = None;
                return;
            }
            match inflight
                .receiver
                .lock()
                .expect("projection rx lock")
                .try_recv()
            {
                Ok(projection) => Some(projection),
                Err(mpsc::error::TryRecvError::Empty) => {
                    if now >= inflight.deadline
                        && let Some(sender) = inflight.sender.take()
                    {
                        if let Some(task) = &inflight.task {
                            task.abort();
                        }
                        let _ = sender.send(session_catalog_refusal(
                            inflight.request.clone(),
                            SessionCatalogStatus::Busy,
                        ));
                    }
                    return;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => Some(None),
            }
        };
        let mut inflight = self.inflight.take().expect("checked above");
        // Задача проекции уже отправила итог в канал и завершается следом:
        // её ручка здесь только отпускается.
        drop(inflight.task.take());
        let Some(sender) = inflight.sender.take() else {
            return;
        };
        let binding = match (current, live, session) {
            (Some(current), Some(live), Some(session)) => Some((current, live, session)),
            _ => None,
        };
        let token_matches = binding.is_some_and(|(current, live, session)| {
            current == &inflight.token && inflight.token.matches_live_process(live, session)
        });
        let stale = now >= inflight.deadline || busy;
        if token_matches && !stale {
            let reply = Self::reply_from_projection(inflight.request.clone(), ready.flatten());
            match sender.send(reply) {
                Ok(()) => {}
                Err(_) => self.clear_snapshot(),
            }
        } else {
            // Тот же подтверждённый процесс, но событие, срок или поколение
            // сделали ответ временно несвежим. Сменившийся, умерший или
            // неподтверждённый процесс — уже недоступность.
            let same_process = binding.is_some_and(|(current, live, session)| {
                current.process_seq == inflight.token.process_seq
                    && inflight.token.matches_live_process(live, session)
            });
            let status = if same_process {
                SessionCatalogStatus::Busy
            } else {
                SessionCatalogStatus::Unavailable
            };
            let _ = sender.send(session_catalog_refusal(inflight.request, status));
        }
    }

    /// Ответ из проекции: снимок и ключи выбора свежие и случайные. Пустой
    /// каталог навыков — всё равно `Ready` с номером снимка.
    fn reply_from_projection(
        request: RequestSessionCatalog,
        projection: Option<SessionCommandsProjection>,
    ) -> SessionCatalogReply {
        let Some(projection) = projection else {
            return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
        };
        let choices = match &projection {
            SessionCommandsProjection::Unavailable => {
                return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
            }
            SessionCommandsProjection::Empty => Vec::new(),
            SessionCommandsProjection::Choices(choices) => choices
                .iter()
                .filter(|choice| choice.kind() == SessionCommandKind::Skill)
                .filter_map(|choice| choice.display_name().strip_prefix("skill:"))
                .collect::<Vec<_>>(),
        };
        let mut names: Vec<String> = Vec::with_capacity(choices.len());
        let mut seen: HashSet<String> = HashSet::new();
        for name in choices {
            if !valid_session_catalog_name(name) || !seen.insert(name.to_lowercase()) {
                return session_catalog_refusal(request, SessionCatalogStatus::Unavailable);
            }
            names.push(name.to_owned());
        }
        SessionCatalogReply {
            request: Some(request),
            status: SessionCatalogStatus::Ready as i32,
            snapshot_id: Uuid::now_v7().to_string(),
            entries: names
                .into_iter()
                .map(|name| SessionCatalogEntry {
                    selection_id: Uuid::now_v7().to_string(),
                    kind: SessionCatalogEntryKind::PiProjectSkill as i32,
                    name,
                })
                .collect(),
        }
    }
}

/// Живая идентичность прямого процесса из `/proc`: номер и время старта
/// совпадают, процесс не зомби. Исчезнувший, завершающийся или нечитаемый
/// процесс — отказ, а не доверие закэшированным числам запуска.
pub fn live_process_identity(pid: u32, start_ticks: u64) -> Option<(u32, u64)> {
    if pid == 0 || start_ticks == 0 {
        return None;
    }
    let live = crate::containment::stat(pid).ok()?;
    (!live.zombie && live.member.pid == pid && live.member.start_ticks == start_ticks)
        .then_some((pid, start_ticks))
}

/// Форма запроса от хаба: харнесс Pi и канонические непустые UUID.
fn request_shape_ok(request: &RequestSessionCatalog) -> bool {
    request.harness == "pi"
        && canonical_uuid(&request.request_id)
        && canonical_uuid(&request.conversation_id)
        && canonical_uuid(&request.execution_id)
        && request.execution_generation != 0
}

/// Канонический непустой UUID ровно в той форме, что печатает `Uuid`.
pub fn canonical_uuid(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|parsed| parsed != Uuid::nil() && parsed.to_string() == text)
}

/// Канонический доверенный рабочий каталог из запуска. Канонизируется только
/// он — путь из ответа Pi файловыми вызовами не трогается: совпадение
/// проверяется строкой сырого ответа с этим доверенным видом.
fn canonical_trusted(workdir: &Path) -> Option<PathBuf> {
    let canonical = workdir.canonicalize().ok()?;
    let text = canonical.to_str()?;
    (clean_absolute(text) && canonical.is_dir()).then_some(canonical)
}

/// Чистый абсолютный путь по сырым сегментам строки: без управляющих
/// символов, обратных слэшей, пустых сегментов, `.`/`..` и завершающего
/// слэша (кроме корня) — как у проекции Codex.
fn clean_absolute(text: &str) -> bool {
    if !text.starts_with('/') || text.contains('\\') || text.chars().any(char::is_control) {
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

/// Форма ответа Pi: именно `response` на `get_commands` с явным успехом и
/// телом. Отказ сервера и чужие формы проекции не проходят.
fn response_shape_ok(frame: &Value) -> bool {
    frame.get("type").and_then(Value::as_str) == Some("response")
        && frame.get("command").and_then(Value::as_str) == Some("get_commands")
        && frame.get("success").and_then(Value::as_bool) == Some(true)
        && frame.get("error").is_none_or(|error| error.is_null())
        && frame.get("data").is_some_and(Value::is_object)
}

/// Счётчик записи, который обрывает сериализацию сразу за пределом: цена
/// проверки ограничена пределом, а не размером чужого значения.
struct LimitedWriter {
    written: usize,
    limit: usize,
}

impl std::io::Write for LimitedWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(buffer.len());
        if next > self.limit {
            return Err(std::io::Error::other("session catalog response too large"));
        }
        self.written = next;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Ответ влезает в предел именно как JSON: экранирование считается той же
/// записью и обрывает обход на границе, поэтому ни раздутые escape, ни
/// огромное значение не требуют полного прохода и второй копии.
fn frame_within_limit(frame: &Value) -> bool {
    let mut writer = LimitedWriter {
        written: 0,
        limit: MAX_RPC_RESPONSE_BYTES,
    };
    serde_json::to_writer(&mut writer, frame).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn request() -> RequestSessionCatalog {
        RequestSessionCatalog {
            request_id: Uuid::now_v7().to_string(),
            conversation_id: Uuid::now_v7().to_string(),
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            harness: "pi".into(),
        }
    }

    fn token() -> CatalogToken {
        CatalogToken {
            process_seq: 1,
            epoch: 0,
            session: "/synthetic/session.jsonl".into(),
            cwd: PathBuf::from("/srv/synthetic/project"),
            control_generation: 1,
            runtime_seq: 1,
            pid: 4242,
            start_ticks: 99,
        }
    }

    fn started(execution_id: Uuid, workdir: &Path) -> CatalogStart {
        CatalogStart {
            execution_id,
            generation: 1,
            session: "/synthetic/session.jsonl".into(),
            workdir: workdir.to_path_buf(),
            pid: 4242,
            start_ticks: 99,
            version: Some(CATALOG_VERSION_LABEL.into()),
            primary: true,
        }
    }

    /// Готовый каталог, чья проекция уже легла в канал: публикацию можно
    /// проверять без ожидания фоновой задачи.
    async fn ready_catalog(workdir: &Path) -> (LiveCatalog, CatalogToken, SessionCatalogHandle) {
        let mut live = LiveCatalog::new();
        let request = request();
        live.note_started(started(
            Uuid::parse_str(&request.execution_id).unwrap(),
            workdir,
        ));
        let token = live.current_token(1, 1).expect("token");
        let (rpc_id, handle) = live
            .begin(request, token.clone(), Duration::from_secs(5))
            .expect("begin");
        let frame = json!({"id": rpc_id, "type": "response", "command": "get_commands",
            "success": true, "data": {"commands": []}});
        assert!(live.take_response(&frame));
        let notify = live.projection_notify().expect("projection notify");
        tokio::time::timeout(Duration::from_secs(5), notify.notified())
            .await
            .expect("projection finished");
        (live, token, handle)
    }

    /// Публикация имён требует не только совпавших чисел запуска, но и
    /// подтверждённого ядром живого процесса: чужие тики и отсутствие
    /// идентичности отказывают, а верная идентичность по-прежнему даёт Ready.
    #[tokio::test]
    async fn ready_reply_needs_verified_live_process() {
        let cwd = tempfile::tempdir().unwrap();
        let session = "/synthetic/session.jsonl";

        let (mut live, token, mut handle) = ready_catalog(cwd.path()).await;
        live.settle(Some(&token), Some((4242, 99)), Some(session), false);
        assert_eq!(
            handle.try_take().expect("reply").status,
            SessionCatalogStatus::Ready as i32
        );

        let (mut live, token, mut handle) = ready_catalog(cwd.path()).await;
        live.settle(Some(&token), Some((4242, 100)), Some(session), false);
        assert_eq!(
            handle.try_take().expect("reply").status,
            SessionCatalogStatus::Unavailable as i32
        );

        let (mut live, token, mut handle) = ready_catalog(cwd.path()).await;
        live.settle(Some(&token), None, Some(session), false);
        assert_eq!(
            handle.try_take().expect("reply").status,
            SessionCatalogStatus::Unavailable as i32
        );
    }

    /// Настоящий `/proc`: живому процессу верят, чужим тикам, зомби и
    /// исчезнувшему процессу — нет.
    #[test]
    fn live_identity_rejects_wrong_ticks_zombie_and_gone() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("read _")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn shell");
        let pid = child.id();
        let ticks = crate::containment::start_ticks(pid).expect("live ticks");
        assert_eq!(live_process_identity(pid, ticks), Some((pid, ticks)));
        assert_eq!(live_process_identity(pid, ticks + 1), None);
        assert_eq!(live_process_identity(0, ticks), None);

        child.kill().expect("kill shell");
        // Дождаться выхода, не забирая статус: процесс остаётся зомби.
        let raw = i32::try_from(pid).expect("pid fits");
        let child_pid = rustix::process::Pid::from_raw(raw).expect("non-zero pid");
        rustix::process::waitid(
            rustix::process::WaitId::Pid(child_pid),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        )
        .expect("waitid");
        assert_eq!(live_process_identity(pid, ticks), None);
        child.wait().expect("reap shell");
        assert_eq!(live_process_identity(pid, ticks), None);
    }

    #[test]
    fn response_shape_and_size_bounds_reject_before_projection() {
        let good = json!({"id": "x", "type": "response", "command": "get_commands",
            "success": true, "data": {"commands": []}});
        assert!(response_shape_ok(&good));
        assert!(frame_within_limit(&good));
        for bad in [
            json!({"type": "response", "command": "get_state", "success": true, "data": {}}),
            json!({"type": "response", "command": "get_commands", "success": false,
                "error": "synthetic", "data": {"commands": []}}),
            json!({"type": "response", "command": "get_commands", "success": true,
                "error": "synthetic", "data": {"commands": []}}),
            json!({"type": "event", "command": "get_commands", "success": true, "data": {}}),
            json!({"type": "response", "command": "get_commands", "success": true}),
        ] {
            assert!(!response_shape_ok(&bad), "{bad}");
        }
        let huge = json!({"type": "response", "command": "get_commands", "success": true,
            "data": {"commands": [], "pad": "x".repeat(MAX_RPC_RESPONSE_BYTES + 1)}});
        assert!(!frame_within_limit(&huge));
        // Предел считается по JSON-строке: сырые байты значения меньше
        // мегабайта, а экранирование управления выводит ответ за границу.
        let escaped = json!({"type": "response", "command": "get_commands", "success": true,
            "data": {"commands": [], "pad": "\u{1}".repeat(200_000)}});
        assert!(!frame_within_limit(&escaped));
        let fits = json!({"type": "response", "command": "get_commands", "success": true,
            "data": {"commands": [], "pad": "\u{1}".repeat(100_000)}});
        assert!(frame_within_limit(&fits));
    }

    #[test]
    fn live_identity_needs_both_process_fields_and_the_same_session() {
        let token = token();
        assert!(token.matches_live_process((4242, 99), "/synthetic/session.jsonl"));
        assert!(!token.matches_live_process((4243, 99), "/synthetic/session.jsonl"));
        assert!(!token.matches_live_process((4242, 100), "/synthetic/session.jsonl"));
        assert!(!token.matches_live_process((4242, 99), "/synthetic/other.jsonl"));
        assert!(!token.matches_live_process((0, 99), "/synthetic/session.jsonl"));
    }

    #[tokio::test]
    async fn stale_response_id_is_ignored_until_the_matching_one() {
        let cwd = tempfile::tempdir().unwrap();
        let mut live = LiveCatalog::new();
        let request = request();
        live.note_started(started(
            Uuid::parse_str(&request.execution_id).unwrap(),
            cwd.path(),
        ));
        let token = live.current_token(1, 1).expect("token");
        let (rpc_id, mut handle) = live
            .begin(request, token, Duration::from_secs(5))
            .expect("begin");
        let stale = json!({"id": "canterlot_pi_catalog_other", "type": "response",
            "command": "get_commands", "success": true, "data": {"commands": []}});
        assert!(!live.take_response(&stale));
        assert!(live.is_active(), "a stale id must not finish the request");
        let good = json!({"id": rpc_id, "type": "response", "command": "get_commands",
            "success": true, "data": {"commands": []}});
        assert!(live.take_response(&good));
        let _ = handle.try_take();
    }

    #[tokio::test]
    async fn ready_reply_is_revoked_between_delivery_and_take() {
        let cwd = tempfile::tempdir().unwrap();
        let skill = cwd.path().join(".pi/skills/review");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), b"synthetic\n").unwrap();
        let mut live = LiveCatalog::new();
        let request = request();
        live.note_started(started(
            Uuid::parse_str(&request.execution_id).unwrap(),
            cwd.path(),
        ));
        let token = live.current_token(1, 1).expect("token");
        let (rpc_id, mut handle) = live
            .begin(request, token.clone(), Duration::from_secs(5))
            .expect("begin");
        let frame = json!({"id": rpc_id, "type": "response", "command": "get_commands",
        "success": true, "data": {"commands": [
            {"name": "skill:review", "description": "synthetic skill", "source": "skill",
             "sourceInfo": {"path": skill.join("SKILL.md"), "source": "auto",
                "scope": "project", "origin": "top-level",
                "baseDir": cwd.path().join(".pi")}},
        ]}});
        assert!(live.take_response(&frame));
        let notify = live.projection_notify().expect("projection notify");
        tokio::time::timeout(Duration::from_secs(5), notify.notified())
            .await
            .expect("projection finished");
        live.settle(
            Some(&token),
            Some((4242, 99)),
            Some("/synthetic/session.jsonl"),
            false,
        );
        // Ответ уже лежит в ручке, но снимок обесценен до забора: стража
        // отзывает его здесь, между доставкой и `try_take`.
        live.invalidate(SessionCatalogStatus::Busy);
        let refusal = handle.try_take().expect("revoked reply");
        assert_eq!(refusal.status, SessionCatalogStatus::Busy as i32);
    }

    #[test]
    fn debug_does_not_leak_session_or_cwd() {
        let text = format!("{:?}", token());
        assert!(!text.contains("/srv/synthetic"), "{text}");
        assert!(!text.contains("session.jsonl"), "{text}");
    }

    #[test]
    fn second_begin_is_busy_and_wrong_execution_is_unavailable() {
        let mut live = LiveCatalog::new();
        let yours = request();
        live.note_started(started(
            Uuid::parse_str(&yours.execution_id).unwrap(),
            Path::new("/srv/synthetic/project"),
        ));
        // Каталог запуска не существует на диске: доверенного вида нет.
        assert!(live.current_token(1, 1).is_none());
        // Живая ручка держит место: второй запрос получает занятость.
        let (_rpc, _first) = live
            .begin(yours.clone(), token(), Duration::from_secs(5))
            .expect("first begin");
        assert_eq!(
            live.begin(request(), token(), Duration::from_secs(5))
                .map(|_| ()),
            Err(SessionCatalogStatus::Busy)
        );
        // Чужой идентификатор исполнения — недоступность без ожидания.
        let mut live = LiveCatalog::new();
        live.note_started(started(Uuid::now_v7(), Path::new("/srv/synthetic/project")));
        assert_eq!(
            live.begin(yours, token(), Duration::from_secs(5))
                .map(|_| ()),
            Err(SessionCatalogStatus::Unavailable)
        );
    }

    #[test]
    fn expired_pending_does_not_block_the_next_begin() {
        let mut live = LiveCatalog::new();
        let yours = request();
        live.note_started(started(
            Uuid::parse_str(&yours.execution_id).unwrap(),
            Path::new("/srv/synthetic/project"),
        ));
        let (_id, mut first) = live
            .begin(yours.clone(), token(), Duration::ZERO)
            .expect("first begin");
        // Нулевой срок уже вышел к следующему открытию: первый получает
        // занятость, второй занимает место без ожидания кадра Pi.
        let mut second_request = yours.clone();
        second_request.request_id = Uuid::now_v7().to_string();
        let (_id, second) = live
            .begin(second_request, token(), Duration::from_secs(5))
            .expect("second begin after expiry");
        let refusal = first.try_take().expect("first answered");
        assert_eq!(refusal.status, SessionCatalogStatus::Busy as i32);
        assert_eq!(refusal.request.as_ref(), Some(&yours));
        drop(second);
    }

    #[test]
    fn dropped_handle_releases_the_slot_and_a_live_one_keeps_it() {
        let cwd = tempfile::tempdir().unwrap();
        let mut live = LiveCatalog::new();
        let yours = request();
        live.note_started(started(
            Uuid::parse_str(&yours.execution_id).unwrap(),
            cwd.path(),
        ));
        let token = live.current_token(1, 1).expect("token");
        let (_id, handle) = live
            .begin(yours.clone(), token.clone(), Duration::from_secs(5))
            .expect("first begin");
        // Живая ручка — не мусор: следующий запрос получает занятость.
        live.reap_stale();
        assert!(live.is_active());
        let mut second_request = yours.clone();
        second_request.request_id = Uuid::now_v7().to_string();
        assert_eq!(
            live.begin(second_request, token.clone(), Duration::from_secs(5))
                .map(|_| ()),
            Err(SessionCatalogStatus::Busy)
        );
        // Брошенная ручка место освобождает.
        drop(handle);
        live.reap_stale();
        assert!(!live.is_active());
        let mut third_request = yours.clone();
        third_request.request_id = Uuid::now_v7().to_string();
        assert!(
            live.begin(third_request, token, Duration::from_secs(5))
                .is_ok()
        );
    }

    #[test]
    fn reply_keeps_only_skill_names_with_pi_kind() {
        let cwd = tempfile::tempdir().unwrap();
        let dir = cwd.path().join(".pi/skills/review");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), b"synthetic\n").unwrap();
        let prompt_dir = cwd.path().join(".pi/prompts");
        std::fs::create_dir_all(&prompt_dir).unwrap();
        std::fs::write(prompt_dir.join("deploy.md"), b"synthetic\n").unwrap();
        let frame = json!({
            "type": "response", "command": "get_commands", "success": true,
            "data": {"commands": [
                {"name": "deploy", "description": "synthetic prompt", "source": "prompt",
                 "sourceInfo": {"path": prompt_dir.join("deploy.md"), "source": "auto",
                    "scope": "project", "origin": "top-level", "baseDir": cwd.path().join(".pi")}},
                {"name": "skill:review", "description": "synthetic skill", "source": "skill",
                 "sourceInfo": {"path": dir.join("SKILL.md"), "source": "auto",
                    "scope": "project", "origin": "top-level", "baseDir": cwd.path().join(".pi")}},
            ]},
        });
        let projection = project_session_commands(cwd.path(), &frame, "synthetic-token");
        assert!(matches!(projection, SessionCommandsProjection::Choices(_)));
        let reply = LiveCatalog::reply_from_projection(request(), Some(projection));
        assert_eq!(reply.status, SessionCatalogStatus::Ready as i32);
        assert_eq!(reply.entries.len(), 1);
        assert_eq!(reply.entries[0].name, "review");
        assert_eq!(
            reply.entries[0].kind,
            SessionCatalogEntryKind::PiProjectSkill as i32
        );
        assert!(canonical_uuid(&reply.entries[0].selection_id));
        assert!(canonical_uuid(&reply.snapshot_id));

        let empty =
            LiveCatalog::reply_from_projection(request(), Some(SessionCommandsProjection::Empty));
        assert_eq!(empty.status, SessionCatalogStatus::Ready as i32);
        assert!(empty.entries.is_empty() && canonical_uuid(&empty.snapshot_id));

        let unavailable = LiveCatalog::reply_from_projection(
            request(),
            Some(SessionCommandsProjection::Unavailable),
        );
        assert_eq!(unavailable.status, SessionCatalogStatus::Unavailable as i32);
        assert!(unavailable.snapshot_id.is_empty() && unavailable.entries.is_empty());
    }
}
