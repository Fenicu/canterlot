//! Клиент обновлялки по unix-сокету: `GET /status` и `POST /apply`.
//!
//! Обновлялка — отдельный контейнер, включённый владельцем (`compose.updater.yaml`). Пока
//! его нет, сокета нет и кнопки нет. Протокол — HTTP/1.1 с JSON, по одному запросу на
//! соединение; доступ даёт само право на файл сокета, поэтому ни токенов, ни подписи здесь
//! нет.
//!
//! Пока ход обновления идёт, вид обновлялки обновляется в фоне раз в две секунды: PWA не
//! должна ждать сокет на каждом запросе, а после перезапуска хаба запись читается заново
//! при первом же `GET /api/v1/hub-release`.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

use super::{RunView, UpdaterView};

/// Где обновлялка держит сокет внутри контейнера хаба.
pub const SOCKET_PATH: &str = "/run/updater/updater.sock";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// `/apply` проверяет выпуск и скачивает его файлы до ответа: это дольше `/status`.
const APPLY_TIMEOUT: Duration = Duration::from_secs(120);
/// Пока ход идёт, хаб сам спрашивает `/status` с этим шагом.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;

/// Состояние обновлялки на один запрос `/status`.
#[derive(Debug, Clone)]
pub struct Status {
    pub available: bool,
    pub reason: Option<String>,
    pub run: Option<RunView>,
}

/// Итог `/apply`: запущен новый ход или обновлялка отказала своим кодом.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Started { run_id: String },
    Refused { code: String },
}

/// Почему связи с обновлялкой нет.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientError {
    /// Сокета нет: обновлялка не включена в `COMPOSE_FILE`.
    Absent,
    /// Сокет есть, но соединение, протокол или ответ не годятся.
    Unavailable,
    /// Обновлялка ответила `400`: заявка не подошла её версии протокола.
    Rejected,
}

impl ClientError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Absent => "not_enabled",
            Self::Unavailable | Self::Rejected => "unavailable",
        }
    }
}

#[derive(Deserialize)]
struct WireStatus {
    available: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    run: Option<RunView>,
}

#[derive(Deserialize)]
struct WireStarted {
    run_id: String,
}

#[derive(Deserialize)]
struct WireRefusal {
    code: String,
}

/// Транспорт к сокету обновлялки.
#[derive(Debug, Clone)]
pub struct Client {
    socket: PathBuf,
    connect_timeout: Duration,
    status_timeout: Duration,
    apply_timeout: Duration,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            connect_timeout: CONNECT_TIMEOUT,
            status_timeout: STATUS_TIMEOUT,
            apply_timeout: APPLY_TIMEOUT,
        }
    }

    pub async fn status(&self) -> Result<Status, ClientError> {
        let (code, body) = self
            .call("GET", "/status", None, self.status_timeout)
            .await?;
        if code != 200 {
            return Err(ClientError::Unavailable);
        }
        let wire: WireStatus =
            serde_json::from_slice(&body).map_err(|_| ClientError::Unavailable)?;
        Ok(Status {
            available: wire.available,
            reason: wire.reason,
            run: wire.run,
        })
    }

    pub async fn apply(
        &self,
        version: &str,
        hub_version: &str,
        request_id: &str,
    ) -> Result<ApplyOutcome, ClientError> {
        let body = serde_json::json!({
            "version": version,
            "hub_version": hub_version,
            "request_id": request_id,
        });
        let (code, body) = self
            .call("POST", "/apply", Some(&body), self.apply_timeout)
            .await?;
        match code {
            202 => serde_json::from_slice::<WireStarted>(&body)
                .map(|started| ApplyOutcome::Started {
                    run_id: started.run_id,
                })
                .map_err(|_| ClientError::Unavailable),
            409 => serde_json::from_slice::<WireRefusal>(&body)
                .map(|refusal| ApplyOutcome::Refused { code: refusal.code })
                .map_err(|_| ClientError::Unavailable),
            400 => Err(ClientError::Rejected),
            _ => Err(ClientError::Unavailable),
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<(u16, Vec<u8>), ClientError> {
        let mut stream =
            tokio::time::timeout(self.connect_timeout, UnixStream::connect(&self.socket))
                .await
                .map_err(|_| ClientError::Unavailable)?
                .map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        ClientError::Absent
                    } else {
                        ClientError::Unavailable
                    }
                })?;
        let payload = match body {
            Some(body) => serde_json::to_vec(body).map_err(|_| ClientError::Unavailable)?,
            None => Vec::new(),
        };
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: updater\r\nAccept: application/json\r\n\
             Connection: close\r\n"
        );
        if body.is_some() {
            head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        head.push_str("\r\n");
        let exchange = async {
            stream
                .write_all(head.as_bytes())
                .await
                .map_err(|_| ClientError::Unavailable)?;
            if !payload.is_empty() {
                stream
                    .write_all(&payload)
                    .await
                    .map_err(|_| ClientError::Unavailable)?;
            }
            stream.flush().await.map_err(|_| ClientError::Unavailable)?;
            read_response(&mut stream).await
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| ClientError::Unavailable)?
    }
}

/// Ответ обновлялки: HTTP/1.1, поэтому тело по `Content-Length` или чанками; сервер,
/// закрывающий соединение, дочитывается до конца.
async fn read_response(stream: &mut UnixStream) -> Result<(u16, Vec<u8>), ClientError> {
    let mut buffered = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(end) = find(&buffered, b"\r\n\r\n") {
            break end;
        }
        if buffered.len() > MAX_HEAD {
            return Err(ClientError::Unavailable);
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| ClientError::Unavailable)?;
        if read == 0 {
            return Err(ClientError::Unavailable);
        }
        buffered.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(&buffered[..head_end]).map_err(|_| ClientError::Unavailable)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(ClientError::Unavailable)?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or(ClientError::Unavailable)?;
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("content-length") {
            content_length = value.parse::<usize>().ok();
        } else if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.split(',').any(|part| part.trim() == "chunked");
        }
    }
    let mut body = buffered[head_end + 4..].to_vec();
    if chunked {
        loop {
            match decode_chunked(&body)? {
                Some(decoded) => {
                    body = decoded;
                    break;
                }
                None => read_chunk(stream, &mut body).await?,
            }
        }
    } else if let Some(length) = content_length {
        if body.len() > MAX_BODY || length > MAX_BODY {
            return Err(ClientError::Unavailable);
        }
        while body.len() < length {
            let read = stream
                .read(&mut chunk)
                .await
                .map_err(|_| ClientError::Unavailable)?;
            if read == 0 {
                return Err(ClientError::Unavailable);
            }
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(length);
    } else {
        drain(stream, &mut body).await?;
    }
    Ok((code, body))
}

async fn drain(stream: &mut UnixStream, body: &mut Vec<u8>) -> Result<(), ClientError> {
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| ClientError::Unavailable)?;
        if read == 0 {
            return Ok(());
        }
        if body.len() + read > MAX_BODY {
            return Err(ClientError::Unavailable);
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

/// Дочитать ещё кусок тела; конец соединения до конца чанков — ошибка протокола.
async fn read_chunk(stream: &mut UnixStream, body: &mut Vec<u8>) -> Result<(), ClientError> {
    let mut chunk = [0u8; 4096];
    let read = stream
        .read(&mut chunk)
        .await
        .map_err(|_| ClientError::Unavailable)?;
    if read == 0 || body.len() + read > MAX_BODY + MAX_HEAD {
        return Err(ClientError::Unavailable);
    }
    body.extend_from_slice(&chunk[..read]);
    Ok(())
}

/// Разбор чанков из уже прочитанного. `Ok(None)` — данных пока мало, нужно дочитать.
fn decode_chunked(input: &[u8]) -> Result<Option<Vec<u8>>, ClientError> {
    let mut output = Vec::new();
    let mut position = 0;
    loop {
        let Some(end) = find(&input[position..], b"\r\n").map(|end| position + end) else {
            return Ok(None);
        };
        let line =
            std::str::from_utf8(&input[position..end]).map_err(|_| ClientError::Unavailable)?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or_default().trim(), 16)
            .map_err(|_| ClientError::Unavailable)?;
        position = end + 2;
        if size == 0 {
            return Ok(Some(output));
        }
        let end = position.checked_add(size).ok_or(ClientError::Unavailable)?;
        if end + 2 > input.len() {
            return Ok(None);
        }
        output.extend_from_slice(&input[position..end]);
        if output.len() > MAX_BODY {
            return Err(ClientError::Unavailable);
        }
        position = end + 2;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

struct Cached {
    at: Instant,
    status: Status,
}

#[derive(Default)]
struct Cache {
    latest: Mutex<Option<Cached>>,
    poller: Mutex<Option<tokio::task::AbortHandle>>,
}

/// Обновлялка для вида: клиент, короткий кеш и фоновая проверка хода.
pub struct Updater {
    client: Client,
    poll_interval: Duration,
    cache: Arc<Cache>,
}

impl Updater {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            client: Client::new(socket),
            poll_interval: POLL_INTERVAL,
            cache: Arc::new(Cache::default()),
        }
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Состояние для `GET /api/v1/hub-release`. Кеш живёт не дольше шага проверки, поэтому
    /// первый запрос после перезапуска хаба читает обновлялку заново.
    pub async fn view(&self) -> UpdaterView {
        let status = match self.fresh() {
            Some(status) => status,
            None => {
                let status = self.fetch().await;
                self.store(&status);
                if status.available && active(status.run.as_ref()) {
                    self.poll();
                }
                status
            }
        };
        UpdaterView {
            available: status.available,
            reason: status.reason,
            run: status.run,
        }
    }

    /// Передать заявку обновлялке. После запуска вида не кешируем: следующий запрос должен
    /// увидеть уже созданную запись хода.
    pub async fn apply(
        &self,
        version: &str,
        hub_version: &str,
        request_id: &str,
    ) -> Result<ApplyOutcome, ClientError> {
        let outcome = self.client.apply(version, hub_version, request_id).await?;
        if matches!(outcome, ApplyOutcome::Started { .. }) {
            *self
                .cache
                .latest
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
            self.poll();
        }
        Ok(outcome)
    }

    fn fresh(&self) -> Option<Status> {
        let cache = self
            .cache
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        cache
            .as_ref()
            .filter(|cached| cached.at.elapsed() < self.poll_interval)
            .map(|cached| cached.status.clone())
    }

    async fn fetch(&self) -> Status {
        match self.client.status().await {
            Ok(status) => status,
            Err(error) => Status {
                available: false,
                reason: Some(error.reason().to_owned()),
                run: self.last_run(),
            },
        }
    }

    fn last_run(&self) -> Option<RunView> {
        self.cache
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .and_then(|cached| cached.status.run.clone())
    }

    fn store(&self, status: &Status) {
        *self
            .cache
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Cached {
            at: Instant::now(),
            status: status.clone(),
        });
    }

    /// Фоновая проверка идёт, пока ход обновления не закончился. Одна на процесс: второй
    /// вид не запускает ещё одну.
    fn poll(&self) {
        let mut poller = self
            .cache
            .poller
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if poller.is_some() {
            return;
        }
        let client = self.client.clone();
        let cache = self.cache.clone();
        let interval = self.poll_interval;
        let task = tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let status = match client.status().await {
                    Ok(status) => status,
                    Err(error) => Status {
                        available: false,
                        reason: Some(error.reason().to_owned()),
                        run: cache
                            .latest
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_ref()
                            .and_then(|cached| cached.status.run.clone()),
                    },
                };
                let keep = status.available && active(status.run.as_ref());
                *cache
                    .latest
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(Cached {
                    at: Instant::now(),
                    status,
                });
                if !keep {
                    break;
                }
            }
            *cache
                .poller
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = None;
        });
        *poller = Some(task.abort_handle());
    }
}

/// Ход ещё идёт: запись есть, не закончена и состояние не терминальное. Неизвестное
/// состояние считается идущим, пока в записи нет `finished_at`, — так новый `serve` не
/// теряет ход, заведённый другой версией.
fn active(run: Option<&RunView>) -> bool {
    let Some(run) = run else {
        return false;
    };
    let finished = run.finished_at.is_some();
    !finished && !matches!(run.state.as_str(), "idle" | "done" | "restored" | "failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_body_is_decoded_from_partial_reads() {
        let wire = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(wire).unwrap().unwrap(), b"hello world");
        assert!(decode_chunked(b"5\r\nhel").unwrap().is_none());
        assert!(decode_chunked(b"zz\r\nx").is_err());
    }

    #[test]
    fn unknown_run_state_is_active_until_it_has_a_finish_time() {
        let running = run_with("migrating", None);
        assert!(active(Some(&running)));
        let done = run_with("done", None);
        assert!(!active(Some(&done)));
        let finished = run_with("mystery", Some("2026-12-07T10:05:00Z"));
        assert!(!active(Some(&finished)));
        assert!(!active(None));
    }

    fn run_with(state: &str, finished_at: Option<&str>) -> RunView {
        RunView {
            schema: 1,
            id: "run-1".into(),
            from: "1.0.0".into(),
            target: "1.0.1".into(),
            state: state.into(),
            helper: None,
            steps: Vec::new(),
            outcome: None,
            error_code: None,
            sticky_no_restore: false,
            started_at: "2026-12-07T10:00:00Z".into(),
            finished_at: finished_at.map(str::to_owned),
        }
    }
}
