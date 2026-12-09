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
        process::{DataLayout, LayoutError, ServerProcess},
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

    fn terminal(state: &'static str, reason: &'static str) -> Self {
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

/// Сообщения задачи входа циклу сеанса: состояние попытки и конец задачи.
pub enum Update {
    State(LoginState),
    /// Задача сняла сервер: попытки больше нет, повторный старт начнёт новую.
    Done,
}

/// Общая с циклом сеанса последняя попытка: повторный старт отдаёт её, не открывая новую.
pub type Snapshot = Arc<Mutex<Option<LoginState>>>;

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

fn publish(snapshot: &Snapshot, out: &mpsc::UnboundedSender<Update>, state: LoginState) {
    if let Ok(mut current) = snapshot.lock() {
        if current.as_ref() == Some(&state) {
            return;
        }
        *current = Some(state.clone());
    }
    let _ = out.send(Update::State(state));
}

async fn cancelled(
    http: &Http,
    attempt: &Attempt,
    stamp: &Path,
    snapshot: &Snapshot,
    out: &mpsc::UnboundedSender<Update>,
) -> LoginState {
    let path = format!("{INTEGRATION}/connect/oauth/{}", attempt.id);
    let _ = http.delete(&path, &[], REQUEST_WAIT).await;
    // Отмена может закончиться входом: исход читается, а не предполагается.
    match http.get(&path, REQUEST_WAIT).await {
        Ok(reply) => match status_of(&reply) {
            ("complete", _) => complete(http, stamp).await,
            ("pending", _) => LoginState::terminal("cancelled", "cancelled"),
            ("failed", message) => LoginState::terminal("failed", failure_reason(message)),
            ("expired", _) => LoginState::terminal("expired", "expired"),
            _ => LoginState::terminal("cancelled", "cancelled"),
        },
        Err(_) => LoginState::terminal("cancelled", "cancelled"),
    }
    .tap_publish(snapshot, out)
}

trait TapPublish {
    fn tap_publish(self, snapshot: &Snapshot, out: &mpsc::UnboundedSender<Update>) -> Self;
}

impl TapPublish for LoginState {
    fn tap_publish(self, snapshot: &Snapshot, out: &mpsc::UnboundedSender<Update>) -> Self {
        publish(snapshot, out, self.clone());
        self
    }
}

async fn run_attempt(
    http: &Http,
    stamp: &Path,
    snapshot: &Snapshot,
    out: &mpsc::UnboundedSender<Update>,
    mut cancel: watch::Receiver<bool>,
) -> LoginState {
    match wait_ready(http, &mut cancel).await {
        Readiness::Ok => {}
        // Отмена до `connect`: ссылки и кода ещё нет, наружу уходит только исход.
        Readiness::Cancelled => {
            return LoginState::terminal("cancelled", "cancelled").tap_publish(snapshot, out);
        }
        Readiness::NotReady => {
            return LoginState::terminal("failed", "not_ready").tap_publish(snapshot, out);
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
                return LoginState::terminal("failed", reason).tap_publish(snapshot, out);
            }
        },
        Err(_) => {
            return LoginState::terminal("failed", "server_error").tap_publish(snapshot, out);
        }
    };
    // Отмена, пришедшая во время `connect`: попытку гасим, но ссылку и код не публикуем.
    if *cancel.borrow() {
        let path = format!("{INTEGRATION}/connect/oauth/{}", attempt.id);
        let _ = http.delete(&path, &[], REQUEST_WAIT).await;
        return LoginState::terminal("cancelled", "cancelled").tap_publish(snapshot, out);
    }
    publish(
        snapshot,
        out,
        LoginState::pending(
            attempt.url.clone(),
            attempt.code.clone(),
            attempt.expires_at_ms,
        ),
    );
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
            return cancelled(http, &attempt, stamp, snapshot, out).await;
        }
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            let state = LoginState::terminal("expired", "expired");
            publish(snapshot, out, state.clone());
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
                publish(snapshot, out, state.clone());
                return state;
            }
            "failed" => {
                let state = LoginState::terminal("failed", failure_reason(message));
                publish(snapshot, out, state.clone());
                return state;
            }
            // Терминальное состояние живёт у OpenCode минуту: пропавшая попытка
            // считается истёкшей, а не удачной.
            _ => {
                let state = LoginState::terminal("expired", "expired");
                publish(snapshot, out, state.clone());
                return state;
            }
        }
    }
}

/// Запустить одну попытку входа. Возвращает терминальное состояние; промежуточные уже
/// отправлены в `out`, последнее лежит в `snapshot`.
pub async fn run(
    cfg: OpenCodeConfig,
    data_dir: PathBuf,
    snapshot: Snapshot,
    out: mpsc::UnboundedSender<Update>,
    cancel: watch::Receiver<bool>,
) {
    let state = attempt(&cfg, &data_dir, &snapshot, &out, cancel).await;
    tracing::info!(
        kind = "opencode_login_finished",
        state = state.state,
        reason = state.reason,
        "OpenCode login attempt finished"
    );
    publish(&snapshot, &out, state);
    let _ = out.send(Update::Done);
}

async fn attempt(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    snapshot: &Snapshot,
    out: &mpsc::UnboundedSender<Update>,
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
    let password = format!("opencode-login-{}", uuid::Uuid::now_v7());
    let mut env = env;
    env.push(("OPENCODE_PASSWORD".into(), password.clone().into()));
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
        run_attempt(&http, &stamp, snapshot, out, cancel).await
    }
    .await;
    stop_and_wait(proc).await;
    state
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
