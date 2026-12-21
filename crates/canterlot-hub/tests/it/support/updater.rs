//! Поддельная обновлялка на временном unix-сокете: HTTP/1.1 JSON, как `canterlot updater
//! serve`. Тест задаёт ответы `/status` и `/apply` и ждёт сигнала о запросе, а не спит.
//!
//! `/apply` ведёт себя как настоящий `serve`: один `request_id` — один ход, повтор
//! возвращает тот же `run_id`. Тест может оборвать ответ, отдать сырые байты или готовый
//! отказ, чтобы проверить повтор и разбор ответа.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::watch,
};

/// Ответ `/status` по умолчанию: обновлялка доступна, хода нет.
pub fn idle_status(installed_version: &str) -> Value {
    json!({
        "available": true,
        "reason": null,
        "installed_version": installed_version,
        "run": null,
    })
}

/// Ответ `/status` с переданной записью хода.
pub fn status(run: Value) -> Value {
    json!({
        "available": true,
        "reason": null,
        "installed_version": "0.0.0",
        "run": run,
    })
}

/// Ход обновления в том виде, в каком его отдаёт `/status`.
pub fn run(state: &str, finished: bool) -> Value {
    json!({
        "schema": 1,
        "id": "run-1",
        "from": "1.0.0",
        "target": "1.0.1",
        "state": state,
        "helper": null,
        "steps": [],
        "outcome": if finished { json!("done") } else { Value::Null },
        "error_code": null,
        "sticky_no_restore": false,
        "started_at": "2026-12-07T10:00:00.000Z",
        "finished_at": if finished { json!("2026-12-07T10:05:00.000Z") } else { Value::Null },
    })
}

struct State {
    status: Value,
    /// Готовый ответ `/apply` вместо обычного `202 {run_id}`.
    apply: Option<(u16, Value)>,
    /// Записать запрос `/apply` в `runs`, но закрыть соединение без ответа.
    drop_response: bool,
    /// Оборвать `GET /status` без ответа, оставив `POST /apply` рабочим.
    drop_status: bool,
    /// Сырой ответ на любой запрос (для проверки разбора тела).
    raw: Option<Vec<u8>>,
    status_requests: usize,
    apply_requests: Vec<Value>,
    /// `request_id` → `run_id`: повтор заявки не заводит второй ход.
    runs: HashMap<String, String>,
    next_run: usize,
}

/// Обновлялка с сокетом во временном каталоге. Живёт, пока жив тест.
pub struct FakeUpdater {
    dir: tempfile::TempDir,
    state: Arc<Mutex<State>>,
    statuses: watch::Sender<usize>,
    applies: watch::Sender<usize>,
    server: tokio::task::JoinHandle<()>,
}

impl FakeUpdater {
    pub async fn start() -> Self {
        let dir = tempfile::tempdir().expect("fake updater dir");
        let listener =
            UnixListener::bind(dir.path().join("updater.sock")).expect("fake updater socket");
        let state = Arc::new(Mutex::new(State {
            status: idle_status("0.0.0"),
            apply: None,
            drop_response: false,
            drop_status: false,
            raw: None,
            status_requests: 0,
            apply_requests: Vec::new(),
            runs: HashMap::new(),
            next_run: 0,
        }));
        let (statuses, _) = watch::channel(0);
        let (applies, _) = watch::channel(0);
        let server = {
            let state = state.clone();
            let statuses = statuses.clone();
            let applies = applies.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let state = state.clone();
                    let statuses = statuses.clone();
                    let applies = applies.clone();
                    tokio::spawn(async move {
                        let _ = answer(&mut stream, &state, &statuses, &applies).await;
                    });
                }
            })
        };
        Self {
            dir,
            state,
            statuses,
            applies,
            server,
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("updater.sock")
    }

    pub fn set_status(&self, status: Value) {
        self.state.lock().unwrap().status = status;
    }

    /// Готовый ответ `/apply` (например, `409 running`) вместо обычного хода.
    pub fn set_apply(&self, code: u16, body: Value) {
        self.state.lock().unwrap().apply = Some((code, body));
    }

    /// Снова отвечать обычным ходом.
    pub fn clear_apply(&self) {
        self.state.lock().unwrap().apply = None;
    }

    /// Записать заявку и оборвать соединение без ответа: ответ «потерялся».
    pub fn drop_response(&self, drop: bool) {
        self.state.lock().unwrap().drop_response = drop;
    }

    /// Оборвать только чтение `/status`, чтобы отказ пробы не доказывал старую возможность.
    pub fn drop_status(&self, drop: bool) {
        self.state.lock().unwrap().drop_status = drop;
    }

    /// Отвечать на всё этими байтами: проверка разбора ответа.
    pub fn set_raw(&self, raw: Vec<u8>) {
        self.state.lock().unwrap().raw = Some(raw);
    }

    pub fn status_requests(&self) -> usize {
        self.state.lock().unwrap().status_requests
    }

    pub fn apply_requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().apply_requests.clone()
    }

    /// Сколько разных ходов завёл `/apply`.
    pub fn run_count(&self) -> usize {
        self.state.lock().unwrap().runs.len()
    }

    /// Ждёт, пока обновлялка получит `n` запросов `/status`.
    pub async fn wait_status_requests(&self, n: usize) {
        wait_for(&self.statuses, n).await;
    }

    /// Ждёт, пока обновлялка получит `n` запросов `/apply`.
    pub async fn wait_apply_requests(&self, n: usize) {
        wait_for(&self.applies, n).await;
    }
}

impl Drop for FakeUpdater {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn wait_for(counter: &watch::Sender<usize>, n: usize) {
    let mut rx = counter.subscribe();
    loop {
        if *rx.borrow_and_update() >= n {
            return;
        }
        rx.changed().await.expect("fake updater is alive");
    }
}

async fn answer(
    stream: &mut UnixStream,
    state: &Mutex<State>,
    statuses: &watch::Sender<usize>,
    applies: &watch::Sender<usize>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end;
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or_default();
    let mut length = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[end + 4..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    let mut words = request.split_whitespace();
    let method = words.next().unwrap_or_default();
    let path = words.next().unwrap_or_default();
    let (code, response, drop, raw) = {
        let mut state = state.lock().unwrap();
        if let Some(raw) = state.raw.clone() {
            (0, Value::Null, false, Some(raw))
        } else {
            let (code, response) = match (method, path) {
                ("GET", "/status") => {
                    state.status_requests += 1;
                    let _ = statuses.send(state.status_requests);
                    (200, state.status.clone())
                }
                ("POST", "/apply") => {
                    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    state.apply_requests.push(request.clone());
                    let _ = applies.send(state.apply_requests.len());
                    if let Some((code, response)) = &state.apply {
                        (*code, response.clone())
                    } else {
                        let request_id = request["request_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let run_id = match state.runs.get(&request_id) {
                            Some(run_id) => run_id.clone(),
                            None => {
                                let run_id = request["run_id"]
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| {
                                        state.next_run += 1;
                                        format!("run-{}", state.next_run)
                                    });
                                state.runs.insert(request_id, run_id.clone());
                                run_id
                            }
                        };
                        (202, json!({"run_id": run_id}))
                    }
                }
                _ => (404, json!({"code": "not_found"})),
            };
            let drop = (state.drop_response && method == "POST" && path == "/apply")
                || (state.drop_status && method == "GET" && path == "/status");
            (code, response, drop, None)
        }
    };
    if let Some(raw) = raw {
        stream.write_all(&raw).await?;
        return stream.shutdown().await;
    }
    if drop {
        return stream.shutdown().await;
    }
    let reason = match code {
        200 => "OK",
        202 => "Accepted",
        409 => "Conflict",
        _ => "Unknown",
    };
    let body = serde_json::to_vec(&response).expect("fake updater body");
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.shutdown().await
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
