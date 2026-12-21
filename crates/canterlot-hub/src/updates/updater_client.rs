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

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request,
    client::conn::http1,
    header::{ACCEPT, CONTENT_TYPE, HOST},
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::Value;
use tokio::net::UnixStream;

use super::{RunView, UpdaterView};

/// Где обновлялка держит сокет внутри контейнера хаба.
pub const SOCKET_PATH: &str = "/run/updater/updater.sock";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// `/apply` проверяет выпуск и скачивает его файлы до ответа: это дольше `/status`.
const APPLY_TIMEOUT: Duration = Duration::from_secs(120);
/// Пока ход идёт, хаб сам спрашивает `/status` с этим шагом.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Пределы ответа обновлялки: заголовки и тело — как у своего HTTP-клиента.
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY: usize = 1024 * 1024;

/// Состояние обновлялки на один запрос `/status`.
#[derive(Debug, Clone)]
pub struct Status {
    pub available: bool,
    pub reason: Option<String>,
    pub run: Option<RunView>,
    pub revision: Option<u64>,
    pub current: Option<RunView>,
    pub last: Option<RunView>,
    pub observed_at: Option<String>,
    /// Обновлялка принимает выделенный хабом `run_id` в `/apply`.
    pub run_reservation: bool,
}

/// Итог `/apply`: запущен новый ход или обновлялка отказала своим кодом.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Started {
        run_id: String,
    },
    Refused {
        code: String,
        detail: Option<String>,
    },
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
    #[serde(default)]
    revision: Option<u64>,
    #[serde(default)]
    current: Option<RunView>,
    #[serde(default)]
    last: Option<RunView>,
    #[serde(default)]
    observed_at: Option<String>,
    #[serde(default)]
    run_reservation: bool,
}

#[derive(Deserialize)]
struct WireStarted {
    run_id: String,
}

#[derive(Deserialize)]
struct WireRefusal {
    code: String,
    /// Имена, а не значения: обновлялка присылает их для владельца.
    #[serde(default)]
    detail: Option<String>,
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
            revision: wire.revision,
            current: wire.current,
            last: wire.last,
            observed_at: wire.observed_at,
            run_reservation: wire.run_reservation,
        })
    }

    pub async fn apply(
        &self,
        version: &str,
        hub_version: &str,
        request_id: &str,
    ) -> Result<ApplyOutcome, ClientError> {
        self.apply_reserved(version, hub_version, request_id, None)
            .await
    }

    pub async fn apply_reserved(
        &self,
        version: &str,
        hub_version: &str,
        request_id: &str,
        run_id: Option<&str>,
    ) -> Result<ApplyOutcome, ClientError> {
        let mut body = serde_json::json!({
            "version": version,
            "hub_version": hub_version,
            "request_id": request_id,
        });
        if let Some(run_id) = run_id {
            body["run_id"] = serde_json::json!(run_id);
        }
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
                .map(|refusal| ApplyOutcome::Refused {
                    code: refusal.code,
                    detail: refusal.detail,
                })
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
        let stream = tokio::time::timeout(self.connect_timeout, UnixStream::connect(&self.socket))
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
        let exchange = async {
            let (mut sender, connection) = http1::Builder::new()
                .max_headers(MAX_HEADERS)
                .max_header_size(MAX_HEADER_BYTES)
                .handshake::<_, Full<Bytes>>(TokioIo::new(stream))
                .await
                .map_err(|_| ClientError::Unavailable)?;
            // Соединение обслуживает обмен, пока `SendRequest` не закроется вместе с ним.
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .header(HOST, "updater")
                .header(ACCEPT, "application/json");
            if body.is_some() {
                request = request.header(CONTENT_TYPE, "application/json");
            }
            let request = request
                .body(Full::new(Bytes::from(payload)))
                .map_err(|_| ClientError::Unavailable)?;
            let response = sender
                .send_request(request)
                .await
                .map_err(|_| ClientError::Unavailable)?;
            let status = response.status().as_u16();
            let body = Limited::new(response.into_body(), MAX_BODY)
                .collect()
                .await
                .map_err(|_| ClientError::Unavailable)?
                .to_bytes();
            Ok((status, body.to_vec()))
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| ClientError::Unavailable)?
    }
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
            revision: status.revision,
            current: status.current,
            last: status.last,
            observed_at: status.observed_at,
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
        let result = self.client.apply(version, hub_version, request_id).await;
        self.after_attempt(&result);
        result
    }

    /// Узнаёт у `/status`, понимает ли обновлялка выделенный `run_id`.
    /// Ошибка пробы — не доказательство старой возможности.
    pub async fn reservation_capability(&self) -> Result<bool, ClientError> {
        Ok(self.client.status().await?.run_reservation)
    }

    /// Передаёт заявку с уже проверенной возможностью: старой стороне незнакомое
    /// поле `run_id` не отправляется.
    pub async fn apply_known(
        &self,
        version: &str,
        hub_version: &str,
        request_id: &str,
        run_id: Option<&str>,
    ) -> Result<ApplyOutcome, ClientError> {
        let result = self
            .client
            .apply_reserved(version, hub_version, request_id, run_id)
            .await;
        self.after_attempt(&result);
        result
    }

    /// После любой попытки отправки тёплый снимок `/status` уже не доказательство:
    /// даже потерянный ответ требует свежего чтения для сверки.
    fn after_attempt(&self, result: &Result<ApplyOutcome, ClientError>) {
        *self
            .cache
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        if matches!(result, Ok(ApplyOutcome::Started { .. })) {
            self.poll();
        }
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
                revision: None,
                current: None,
                last: None,
                observed_at: None,
                run_reservation: false,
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
                        revision: None,
                        current: None,
                        last: None,
                        observed_at: None,
                        run_reservation: false,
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
            request_id: None,
            revision: None,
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
