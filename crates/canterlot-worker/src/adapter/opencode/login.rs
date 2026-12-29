//! Вход в OpenCode из приложения: короткоживущий сервер на раскладке воркера и вход по
//! коду устройства.
//!
//! Ссылка на страницу входа, текст инструкции и код не пишутся в журнал: они живут
//! только в ответе `openCodeLoginState` управляющего потока. В лог идут состояние и
//! причина отказа из закрытого набора.
//!
//! Вход идёт через интеграцию `opencode` и только методом `device`. Поле `answer` не
//! передаётся никогда: его скрытое `server` уводит вход на другую Console.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use crate::{
    adapter::opencode::{
        auth, auth_cli,
        http::Http,
        mcp,
        process::{DataLayout, LayoutError, ServerProcess},
        version::{self, LayerPolicy},
    },
    config::OpenCodeConfig,
};

/// Сколько ждать, пока у интеграции появится метод `device`. Замер T0: 2.4.1 — около
/// 5 с, 2.4.6 — около 2 с; потолок с большим запасом на загруженную машину.
const READY_CEILING: Duration = Duration::from_secs(30);
const READY_POLL: Duration = Duration::from_millis(250);
/// Опрос попытки: заметно реже, чем ожидание метода, но чаще, чем нужно человеку.
const ATTEMPT_POLL: Duration = Duration::from_millis(2500);
const REQUEST_WAIT: Duration = Duration::from_secs(10);
const TERM_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT: Duration = Duration::from_secs(2);
/// Запас сверх срока OpenCode, прежде чем признать попытку истёкшей самим.
const EXPIRY_MARGIN: Duration = Duration::from_secs(10);
const INTEGRATION: &str = "/api/integration/opencode";

/// Закрытый набор причин отказа.
pub const REASONS: [&str; 6] = [
    "not_ready",
    "unexpected_flow",
    "denied",
    "expired",
    "server_error",
    "cancelled",
];

/// Состояние попытки без привязки к запросу хаба.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginState {
    pub state: &'static str,
    pub url: String,
    pub user_code: String,
    pub expires_at_ms: u64,
    pub account_label: String,
    pub reason: &'static str,
}

impl LoginState {
    fn pending(url: String, user_code: String, expires_at_ms: u64) -> Self {
        Self {
            state: "pending",
            url,
            user_code,
            expires_at_ms,
            account_label: String::new(),
            reason: "",
        }
    }

    pub(crate) fn terminal(state: &'static str, reason: &'static str) -> Self {
        Self {
            state,
            url: String::new(),
            user_code: String::new(),
            expires_at_ms: 0,
            account_label: String::new(),
            reason,
        }
    }

    fn complete(account_label: String) -> Self {
        Self {
            account_label,
            ..Self::terminal("complete", "")
        }
    }
}

/// Обновление попытки для соединения: состояние и запрос хаба, к которому оно относится.
#[derive(Clone, Debug)]
pub struct Update {
    pub request_id: String,
    pub state: LoginState,
}

/// Одна попытка входа на машину. Живёт на воркере, а не на соединении: обрыв управления
/// её не обрывает, а новое соединение получает последнее состояние под запросом хаба.
pub struct Login {
    shared: Mutex<Shared>,
}

#[derive(Default)]
struct Shared {
    running: Option<Running>,
    attempts: usize,
    /// Последнее состояние попытки: его переотправляет новое соединение.
    current: Option<Update>,
    // Запоздалый повтор старого запроса не должен отменять его замену.
    // Сохраняем только исходы без ссылки и кода устройства.
    recent: std::collections::VecDeque<Update>,
    subscribers: Vec<mpsc::Sender<Update>>,
}

impl Shared {
    fn state(&self, id: &str) -> Option<&LoginState> {
        self.current
            .iter()
            .chain(&self.recent)
            .find(|update| update.request_id == id)
            .map(|update| &update.state)
    }
}

struct Running {
    request_id: String,
    cancel: watch::Sender<bool>,
    /// Попытка закончилась: сервер снят, можно открывать следующую.
    finished: Arc<tokio::sync::Notify>,
}

/// Чем кончился запрос на новую попытку.
pub enum Started {
    /// Попытка с этим запросом уже принята, возвращаем её последнее состояние.
    Running(Option<LoginState>),
    /// Замена уже ждёт остановки сервера или нет места для её ответов.
    Busy,
    /// Открыта новая попытка; состояние придёт обновлением.
    Started,
}

/// Подписка соединения: текущее состояние и поток следующих.
pub struct Connection {
    /// Последнее состояние попытки: новое соединение переотправляет его хабу.
    pub current: Option<Update>,
    updates: mpsc::Receiver<Update>,
}

impl Connection {
    pub async fn recv(&mut self) -> Option<Update> {
        self.updates.recv().await
    }
}

/// Снимает попытку с держателя даже при панике задачи: иначе следующая попытка ждала бы
/// сигнал о конце вечно.
struct AttemptEnd {
    login: Arc<Login>,
    request_id: String,
    finished: Arc<tokio::sync::Notify>,
}

impl Drop for AttemptEnd {
    fn drop(&mut self) {
        self.login.finish(&self.request_id);
        self.finished.notify_one();
    }
}

impl Login {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            shared: Mutex::new(Shared::default()),
        })
    }

    /// Подписка на попытку. Соединение забирает последнее состояние и все следующие.
    pub fn connect(&self) -> Connection {
        let (sender, updates) = mpsc::channel(16);
        let mut shared = self.shared.lock().expect("login lock");
        shared.subscribers.retain(|tx| !tx.is_closed());
        shared.subscribers.push(sender);
        let current = shared.current.clone();
        drop(shared);
        Connection { current, updates }
    }

    /// Запустить попытку или отдать идущую с тем же запросом. Запрос с другим
    /// идентификатором отменяет старую попытку: `opencode serve` на машине один.
    pub fn request(
        self: &Arc<Self>,
        request_id: &str,
        cfg: OpenCodeConfig,
        data_dir: PathBuf,
    ) -> Started {
        self.request_if_ready(request_id, cfg, data_dir, true)
    }

    pub(crate) fn request_if_ready(
        self: &Arc<Self>,
        request_id: &str,
        cfg: OpenCodeConfig,
        data_dir: PathBuf,
        ready: bool,
    ) -> Started {
        let mut shared = self.shared.lock().expect("login lock");
        if let Some(state) = shared.state(request_id) {
            return Started::Running(Some(state.clone()));
        }
        if shared
            .running
            .as_ref()
            .is_some_and(|running| running.request_id == request_id)
        {
            return Started::Running(None);
        }
        // Одновременно живут сервер и максимум одна его замена. Под блокировкой
        // оставляем место для pending и одного исхода. После replace обновления
        // старой попытки отсечёт publish, даже если сервер ещё завершается.
        if !ready
            || shared.attempts >= 2
            || shared
                .subscribers
                .iter()
                .any(|tx| !tx.is_closed() && tx.capacity() < 2)
        {
            return Started::Busy;
        }
        shared.attempts += 1;
        let (cancel, cancel_rx) = watch::channel(false);
        let finished = Arc::new(tokio::sync::Notify::new());
        let previous = shared.running.replace(Running {
            request_id: request_id.to_owned(),
            cancel,
            finished: finished.clone(),
        });
        if let Some(update) = shared.current.take()
            && update.state.state != "pending"
        {
            shared.recent.push_front(update);
            shared.recent.truncate(16);
        }
        drop(shared);
        let login = Arc::clone(self);
        let id = request_id.to_owned();
        tokio::spawn(async move {
            let _end = AttemptEnd {
                login: login.clone(),
                request_id: id.clone(),
                finished,
            };
            if let Some(previous) = previous {
                let _ = previous.cancel.send(true);
                previous.finished.notified().await;
            }
            // Задача сообщает свои состояния, держатель решает, чьи они: так позднее
            // состояние отменённой попытки не затирает новую.
            let (out, mut states) = mpsc::unbounded_channel();
            let pump = {
                let login = login.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    while let Some(state) = states.recv().await {
                        login.publish(&id, state);
                    }
                })
            };
            run(cfg, data_dir, out, cancel_rx).await;
            let _ = pump.await;
        });
        Started::Started
    }

    /// Отменить идущую попытку с этим запросом; исход она сообщит сама.
    pub fn cancel(&self, request_id: &str) -> bool {
        self.cancel_or_reply(request_id).is_none()
    }

    pub(crate) fn cancel_or_reply(&self, request_id: &str) -> Option<LoginState> {
        let shared = self.shared.lock().expect("login lock");
        if let Some(state) = shared.state(request_id)
            && state.state != "pending"
        {
            return Some(state.clone());
        }
        if let Some(running) = &shared.running
            && running.request_id == request_id
        {
            // Канал отмены может уже закрыться, пока исход ещё идёт из задачи.
            let _ = running.cancel.send(true);
            return None;
        }
        Some(LoginState::terminal("cancelled", "cancelled"))
    }

    fn publish(&self, request_id: &str, state: LoginState) {
        let mut shared = self.shared.lock().expect("login lock");
        if !shared
            .running
            .as_ref()
            .is_some_and(|running| running.request_id == request_id)
        {
            // Состояние заменённой или уже снятой попытки: у хаба другой запрос.
            return;
        }
        if shared
            .current
            .as_ref()
            .is_some_and(|update| update.request_id == request_id && update.state == state)
        {
            return;
        }
        let update = Update {
            request_id: request_id.to_owned(),
            state,
        };
        shared.current = Some(update.clone());
        shared
            .subscribers
            .retain(|sender| sender.try_send(update.clone()).is_ok());
    }

    fn finish(&self, request_id: &str) {
        let mut shared = self.shared.lock().expect("login lock");
        shared.attempts -= 1;
        if shared
            .running
            .as_ref()
            .is_some_and(|running| running.request_id == request_id)
        {
            shared.running = None;
        }
    }
}

fn body(reply: &Value) -> &Value {
    reply.get("data").unwrap_or(reply)
}

/// Есть ли у интеграции метод `device`.
fn has_device(reply: &Value) -> bool {
    body(reply)
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|method| method.get("id").and_then(Value::as_str) == Some("device"))
}

/// Готовность интеграции к входу.
enum Readiness {
    Ok,
    /// Владелец отменил попытку, не дождавшись метода `device`.
    Cancelled,
    NotReady,
}

/// Отмена: `Err` от `changed()` значит, что отправителя больше нет (соединение ушло);
/// это отмена, а не повод ждать дальше.
fn is_cancelled(
    changed: Result<(), watch::error::RecvError>,
    cancel: &watch::Receiver<bool>,
) -> bool {
    changed.is_err() || *cancel.borrow()
}

/// Ждём метод `device`: ранний ответ 404 или 503 — «ещё нет», а не отказ. Отмена видна
/// и во время ожидания ответа, и в паузе между опросами.
async fn wait_ready(http: &Http, cancel: &mut watch::Receiver<bool>) -> Readiness {
    let deadline = tokio::time::Instant::now() + READY_CEILING;
    loop {
        if *cancel.borrow() {
            return Readiness::Cancelled;
        }
        tokio::select! {
            reply = http.get(INTEGRATION, REQUEST_WAIT) => {
                if let Ok(reply) = reply
                    && has_device(&reply)
                {
                    return Readiness::Ok;
                }
            }
            changed = cancel.changed() => {
                if is_cancelled(changed, cancel) {
                    return Readiness::Cancelled;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Readiness::NotReady;
        }
        tokio::select! {
            _ = tokio::time::sleep(READY_POLL) => {}
            changed = cancel.changed() => {
                if is_cancelled(changed, cancel) {
                    return Readiness::Cancelled;
                }
            }
        }
    }
}

/// `https` на `opencode.ai` или поддомене, без учётных данных в адресе.
fn login_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let allowed = host == "opencode.ai" || host.ends_with(".opencode.ai");
    allowed.then_some(url)
}

struct Attempt {
    id: String,
    url: String,
    code: String,
    expires_at_ms: u64,
}

/// Проверка ответа `connect`: только автоматический вход без поля `paste`, ссылка на
/// `opencode.ai`. Иначе `unexpected_flow`.
fn attempt_of(reply: &Value) -> Result<Attempt, &'static str> {
    let data = body(reply);
    let mode = data.get("mode").and_then(Value::as_str);
    if mode != Some("auto") {
        return Err("unexpected_flow");
    }
    if data.get("paste").and_then(Value::as_bool) == Some(true) {
        return Err("unexpected_flow");
    }
    let id = data
        .get("attemptID")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("unexpected_flow")?;
    let raw = data
        .get("url")
        .and_then(Value::as_str)
        .ok_or("unexpected_flow")?;
    let url = login_url(raw).ok_or("unexpected_flow")?;
    let code = url
        .query_pairs()
        .find(|(name, _)| name == "user_code")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let expires_at_ms = data
        .pointer("/time/expires")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok(Attempt {
        id: id.to_owned(),
        // Разобранная ссылка: в ней хост уже приведён к нижнему регистру, и обычные
        // расхождения разбора не уезжают владельцу в сыром виде.
        url: url.to_string(),
        code,
        expires_at_ms,
    })
}

fn failure_reason(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if text.contains("denied")
        || text.contains("forbidden")
        || text.contains("not allowed")
        || text.contains("rejected")
    {
        "denied"
    } else if text.contains("expire") {
        "expired"
    } else {
        "server_error"
    }
}

/// Статус попытки: `pending`, `complete`, `failed:<текст>`, `expired`, `gone`.
fn status_of(reply: &Value) -> (&str, &str) {
    let status = body(reply);
    match status.get("status").and_then(Value::as_str) {
        Some("pending") => ("pending", ""),
        Some("complete") => ("complete", ""),
        Some("failed") => (
            "failed",
            status.get("message").and_then(Value::as_str).unwrap_or(""),
        ),
        Some("expired") => ("expired", ""),
        _ => ("gone", ""),
    }
}

/// Потерян ли вход у живого сервера: `needs_auth` у подключения интеграции `opencode`.
/// Читается только после отказа хода; ответ никуда не сохраняется.
pub async fn check_needs_auth(http: &Http) -> bool {
    http.get(INTEGRATION, REQUEST_WAIT)
        .await
        .ok()
        .is_some_and(|reply| auth::needs_auth(&reply))
}

async fn label(http: &Http) -> String {
    match http.get(INTEGRATION, REQUEST_WAIT).await {
        Ok(reply) => auth::connection_label(&reply),
        Err(_) => String::new(),
    }
}

/// Вход состоялся: подпись подключения и метка, по которой каталог пойдёт в пробу заново.
async fn complete(http: &Http, stamp: &Path) -> LoginState {
    let account_label = label(http).await;
    if let Some(parent) = stamp.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(
            kind = "opencode_login_stamp_failed",
            reason = %error,
            "cannot prepare the OpenCode login marker"
        );
    }
    if let Err(error) = auth_cli::write_stamp(stamp) {
        tracing::warn!(
            kind = "opencode_login_stamp_failed",
            reason = %error,
            "signed in, but the catalog marker was not written"
        );
    }
    LoginState::complete(account_label)
}

async fn stop_and_wait(mut proc: ServerProcess) {
    proc.close_stdin();
    if tokio::time::timeout(TERM_GRACE, proc.wait()).await.is_err() {
        proc.signal(rustix::process::Signal::KILL);
        let _ = tokio::time::timeout(KILL_WAIT, proc.wait()).await;
    }
}

async fn cancelled(
    http: &Http,
    attempt: &Attempt,
    stamp: &Path,
    out: &mpsc::UnboundedSender<LoginState>,
) -> LoginState {
    let path = format!("{INTEGRATION}/connect/oauth/{}", attempt.id);
    let _ = http.delete(&path, &[], REQUEST_WAIT).await;
    // Отмена может закончиться входом: исход читается, а не предполагается.
    let state = match http.get(&path, REQUEST_WAIT).await {
        Ok(reply) => match status_of(&reply) {
            ("complete", _) => complete(http, stamp).await,
            ("pending", _) => LoginState::terminal("cancelled", "cancelled"),
            ("failed", message) => LoginState::terminal("failed", failure_reason(message)),
            ("expired", _) => LoginState::terminal("expired", "expired"),
            _ => LoginState::terminal("cancelled", "cancelled"),
        },
        Err(_) => LoginState::terminal("cancelled", "cancelled"),
    };
    let _ = out.send(state.clone());
    state
}

async fn run_attempt(
    http: &Http,
    stamp: &Path,
    out: &mpsc::UnboundedSender<LoginState>,
    mut cancel: watch::Receiver<bool>,
) -> LoginState {
    match wait_ready(http, &mut cancel).await {
        Readiness::Ok => {}
        // Отмена до `connect`: ссылки и кода ещё нет, наружу уходит только исход.
        Readiness::Cancelled => {
            return LoginState::terminal("cancelled", "cancelled");
        }
        Readiness::NotReady => {
            return LoginState::terminal("failed", "not_ready");
        }
    }
    let connect = http
        .post(
            &format!("{INTEGRATION}/connect/oauth"),
            &json!({"methodID": "device"}),
            REQUEST_WAIT,
        )
        .await;
    let attempt = match connect {
        Ok(reply) => match attempt_of(&reply) {
            Ok(attempt) => attempt,
            Err(reason) => {
                return LoginState::terminal("failed", reason);
            }
        },
        Err(_) => {
            return LoginState::terminal("failed", "server_error");
        }
    };
    // Отмена, пришедшая во время `connect`: попытку гасим, но ссылку и код не публикуем.
    if *cancel.borrow() {
        let path = format!("{INTEGRATION}/connect/oauth/{}", attempt.id);
        let _ = http.delete(&path, &[], REQUEST_WAIT).await;
        return LoginState::terminal("cancelled", "cancelled");
    }
    let _ = out.send(LoginState::pending(
        attempt.url.clone(),
        attempt.code.clone(),
        attempt.expires_at_ms,
    ));
    let path = format!("{INTEGRATION}/connect/oauth/{}", attempt.id);
    let remaining = attempt
        .expires_at_ms
        .saturating_sub(crate::machine::now_ms());
    let deadline = (attempt.expires_at_ms > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_millis(remaining) + EXPIRY_MARGIN);
    loop {
        let cancelled_now = tokio::select! {
            changed = cancel.changed() => is_cancelled(changed, &cancel),
            _ = tokio::time::sleep(ATTEMPT_POLL) => false,
        };
        if cancelled_now {
            return cancelled(http, &attempt, stamp, out).await;
        }
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            let state = LoginState::terminal("expired", "expired");
            let _ = out.send(state.clone());
            return state;
        }
        let reply = match http.get(&path, REQUEST_WAIT).await {
            Ok(reply) => reply,
            // Сбой связи — повод повторить, а не хоронить попытку.
            Err(_) => continue,
        };
        let (kind, message) = status_of(&reply);
        match kind {
            "pending" => continue,
            "complete" => {
                let state = complete(http, stamp).await;
                let _ = out.send(state.clone());
                return state;
            }
            "failed" => {
                let state = LoginState::terminal("failed", failure_reason(message));
                let _ = out.send(state.clone());
                return state;
            }
            // Терминальное состояние живёт у OpenCode минуту: пропавшая попытка
            // считается истёкшей, а не удачной.
            _ => {
                let state = LoginState::terminal("expired", "expired");
                let _ = out.send(state.clone());
                return state;
            }
        }
    }
}

/// Одна попытка входа. Возвращает терминальное состояние; промежуточные уже отправлены
/// в `out` в порядке появления.
pub async fn run(
    cfg: OpenCodeConfig,
    data_dir: PathBuf,
    out: mpsc::UnboundedSender<LoginState>,
    cancel: watch::Receiver<bool>,
) {
    let state = attempt(&cfg, &data_dir, &out, cancel).await;
    tracing::info!(
        kind = "opencode_login_finished",
        state = state.state,
        reason = state.reason,
        "OpenCode login attempt finished"
    );
    let _ = out.send(state);
}

async fn attempt(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    out: &mpsc::UnboundedSender<LoginState>,
    cancel: watch::Receiver<bool>,
) -> LoginState {
    // Отмена до запуска сервера: поднимать `opencode serve` не для кого.
    if *cancel.borrow() {
        return LoginState::terminal("cancelled", "cancelled");
    }
    let layout = DataLayout::for_worker(cfg, data_dir);
    let env = match tokio::task::spawn_blocking({
        let cfg = cfg.clone();
        let layout = layout.clone();
        move || {
            let parent: Vec<_> = std::env::vars_os().collect();
            crate::adapter::opencode::process::prepare_layout(&cfg, &layout, &layout.tmp(), parent)
        }
    })
    .await
    {
        Ok(Ok(env)) => env,
        Ok(Err(LayoutError::Refused)) => {
            return LoginState::terminal("failed", "server_error");
        }
        Ok(Err(LayoutError::Io(_))) | Err(_) => {
            return LoginState::terminal("failed", "server_error");
        }
    };
    let Ok(_admission) =
        super::database::Startup::new(&layout.data_home(), super::database::Access::Ordinary)
    else {
        tracing::info!(kind = super::database::BUSY, "OpenCode database busy");
        return LoginState::terminal("failed", "server_error");
    };
    let cli_version = match crate::adapter::cli_version::remembered(&cfg.executable) {
        Some(version) => version,
        None => match version::check(&cfg.executable, &env).await {
            Ok(version) => version,
            Err(_) => return LoginState::terminal("failed", "server_error"),
        },
    };
    let policy = LayerPolicy::for_version(&cli_version);
    let password = format!("opencode-login-{}", uuid::Uuid::now_v7());
    let mut env = env;
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
    // Вход открыт только на проверенных версиях: слой пробы по политике версии не даёт
    // серверу на общей базе ставить на паузу цель владельца из живого процесса.
    if let Some(content) = mcp::probe_config_content(policy) {
        env.push(("OPENCODE_CONFIG_CONTENT".into(), content.into()));
    }
    let mut proc = match ServerProcess::spawn_probe(&cfg.executable, &layout.tmp(), &env).await {
        Ok(proc) => proc,
        Err(_) => return LoginState::terminal("failed", "server_error"),
    };
    let state = async {
        let base = match proc.ready_url(Duration::from_secs(20)).await {
            Ok(base) => base,
            Err(_) => return LoginState::terminal("failed", "server_error"),
        };
        let http = match Http::new(base, password).await {
            Ok(http) => http,
            Err(_) => return LoginState::terminal("failed", "server_error"),
        };
        let stamp = layout.root().join(auth_cli::STAMP);
        run_attempt(&http, &stamp, out, cancel).await
    }
    .await;
    stop_and_wait(proc).await;
    state
}

#[cfg(all(test, feature = "fault-injection"))]
impl Login {
    // Без процесса и сети. Тест управляет моментом появления исхода у подписчиков.
    pub(crate) fn begin_test_attempt(&self, id: &str) -> watch::Receiver<bool> {
        let (cancel, rx) = watch::channel(false);
        let mut shared = self.shared.lock().unwrap();
        assert!(shared.running.is_none());
        shared.attempts += 1;
        shared.running = Some(Running {
            request_id: id.into(),
            cancel,
            finished: Arc::default(),
        });
        rx
    }

    pub(crate) fn complete_test_attempt(&self, id: &str) {
        self.publish(id, LoginState::complete("synthetic".into()));
        self.finish(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_automatic_device_flow_on_opencode_ai_is_accepted() {
        let reply = json!({"data": {
            "attemptID": "attempt", "mode": "auto", "url":
                "https://opencode.ai/auth/device?user_code=AB12&client_id=x",
            "instructions": "Enter code", "time": {"created": 1, "expires": 600001},
        }});
        let attempt = attempt_of(&reply).unwrap();
        assert_eq!(attempt.id, "attempt");
        assert_eq!(attempt.code, "AB12");
        assert_eq!(attempt.expires_at_ms, 600_001);

        for url in [
            "http://opencode.ai/auth",
            "https://opencode.ai.evil.example/auth",
            "https://user:pass@opencode.ai/auth",
            "https://evil.example/opencode.ai",
        ] {
            let mut bad = reply.clone();
            bad["data"]["url"] = url.into();
            assert!(matches!(attempt_of(&bad), Err("unexpected_flow")), "{url}");
        }
        let mut manual = reply.clone();
        manual["data"]["mode"] = "code".into();
        assert!(matches!(attempt_of(&manual), Err("unexpected_flow")));
        let mut paste = reply.clone();
        paste["data"]["paste"] = true.into();
        assert!(matches!(attempt_of(&paste), Err("unexpected_flow")));
        assert!(matches!(
            attempt_of(&json!({"data": {}})),
            Err("unexpected_flow")
        ));
    }

    #[test]
    fn device_is_the_method_we_wait_for() {
        assert!(has_device(
            &json!({"data": {"methods": [{"id": "device"}]}})
        ));
        assert!(has_device(&json!({"methods": [{"id": "device"}]})));
        assert!(!has_device(&json!({"data": {"methods": [{"id": "key"}]}})));
        assert!(!has_device(&json!({"data": {}})));
    }

    #[test]
    fn the_failed_message_maps_to_a_closed_reason() {
        assert_eq!(failure_reason("Access denied"), "denied");
        assert_eq!(failure_reason("not allowed by the org"), "denied");
        assert_eq!(failure_reason("request expired"), "expired");
        assert_eq!(failure_reason("something broke"), "server_error");
        for reason in ["denied", "expired", "server_error"] {
            assert!(REASONS.contains(&reason));
        }
    }

    #[test]
    fn the_code_comes_from_the_query_and_may_be_absent() {
        let reply = json!({"data": {
            "attemptID": "attempt", "mode": "auto",
            "url": "https://opencode.ai/auth/device?client_id=x",
            "time": {"created": 1, "expires": 2},
        }});
        assert_eq!(attempt_of(&reply).unwrap().code, "");
    }
}
