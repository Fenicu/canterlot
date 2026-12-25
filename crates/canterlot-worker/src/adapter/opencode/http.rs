//! HTTP к серверу на loopback: Basic-вход, сроки и разбор ошибок. Ответы сервера могут
//! нести текст разговора и ключи провайдеров, поэтому ни тело, ни адрес запроса не
//! попадают ни в ошибку, ни в журнал.

use reqwest::{Client, Method};
use serde_json::Value;
use std::{borrow::Cow, fmt, time::Duration};

const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_TAG_CHARS: usize = 64;
/// Сервер закрывает простаивающее соединение через 5 с: своё закрываем раньше,
/// иначе запрос на закрытом сокете выглядел бы потерей связи.
const POOL_IDLE: Duration = Duration::from_secs(4);
const CONNECT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    /// Срок вышел или связь оборвалась: исход запроса неизвестен.
    Lost,
    /// Сервер ответил отказом; `tag` — поле `_tag` без текста сообщения.
    Status {
        status: u16,
        tag: String,
        /// Отказ общей базы SQLite: замок снят по сроку, а не по ошибке запроса.
        locked: bool,
    },
    TooLarge,
    Decode,
}

#[derive(Clone)]
pub struct Http {
    client: Client,
    /// Отдельный клиент доказательства и одиночных нативных мутаций: без следования
    /// перенаправлениям, собирается один раз.
    proof_client: Client,
    base: String,
    password: String,
}

impl fmt::Debug for Http {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Http").finish_non_exhaustive()
    }
}

// Имя ошибки из ответа: только ASCII-идентификатор ограниченной длины.
fn error_tag(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("_tag")?.as_str().map(str::to_owned))
        .filter(|tag| {
            !tag.is_empty()
                && tag.len() <= MAX_TAG_CHARS
                && tag.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .unwrap_or_else(|| "UnknownError".to_owned())
}

// Признак замка общей базы: текст нужен только для решения о повторе и наружу не идёт.
fn locked_error(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("locktimeouterror")
        || text.contains("database is locked")
        || text.contains("failed to execute statement")
}

fn surrogate_at(json: &[u8], at: usize) -> Option<u16> {
    let digits = json.get(at..at + 6)?.strip_prefix(br"\u")?;
    let unit = u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
    (0xD800..=0xDFFF).contains(&unit).then_some(unit)
}

// Обратная косая черта бывает только внутри строки и всегда начинает экранирование,
// поэтому проход по ним не путает `\\ud83d` с суррогатом.
fn repair_surrogates(json: &[u8]) -> Cow<'_, [u8]> {
    let mut repaired = Vec::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = json
        .get(at..)
        .and_then(|rest| rest.iter().position(|byte| *byte == b'\\'))
    {
        let escape = at + found;
        at = escape + 2;
        let Some(unit) = surrogate_at(json, escape) else {
            continue;
        };
        let paired = (0xD800..0xDC00).contains(&unit)
            && surrogate_at(json, escape + 6).is_some_and(|low| low >= 0xDC00);
        if paired {
            at = escape + 12;
            continue;
        }
        repaired.extend_from_slice(&json[copied..escape]);
        repaired.extend_from_slice(br"\ufffd");
        copied = escape + 6;
        at = copied;
    }
    if copied == 0 {
        return Cow::Borrowed(json);
    }
    repaired.extend_from_slice(&json[copied..]);
    Cow::Owned(repaired)
}

/// Сервер режет строки по UTF-16, и `JSON.stringify` пишет половину эмодзи как `\ud83d`.
/// serde_json такой строки не принимает, а терять из-за неё весь ответ нельзя.
pub fn decode_json(body: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::from_slice(body).or_else(|error| match repair_surrogates(body) {
        Cow::Owned(repaired) => serde_json::from_slice(&repaired),
        Cow::Borrowed(_) => Err(error),
    })
}

async fn bounded_body(response: &mut reqwest::Response, cap: usize) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HttpError::Lost)? {
        if body.len() + chunk.len() > cap {
            return Err(HttpError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl Http {
    /// Сборка клиента читает системные сертификаты: не на цикле супервизора.
    pub async fn new(base: String, password: String) -> Result<Self, HttpError> {
        let (client, proof_client) =
            tokio::task::spawn_blocking(|| -> Result<(Client, Client), reqwest::Error> {
                let client = crate::tls::client_builder()
                    .no_proxy()
                    .connect_timeout(CONNECT)
                    .pool_idle_timeout(POOL_IDLE)
                    .build()?;
                let proof_client = crate::tls::client_builder()
                    .no_proxy()
                    .connect_timeout(CONNECT)
                    .pool_idle_timeout(POOL_IDLE)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?;
                Ok((client, proof_client))
            })
            .await
            .map_err(|_| HttpError::Lost)?
            .map_err(|_| HttpError::Lost)?;
        Ok(Self {
            client,
            proof_client,
            base,
            password,
        })
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.request_on(&self.client, method, path)
    }

    fn request_on(&self, client: &Client, method: Method, path: &str) -> reqwest::RequestBuilder {
        client
            .request(method, format!("{}{path}", self.base))
            .basic_auth("opencode", Some(&self.password))
    }

    async fn send(
        &self,
        builder: reqwest::RequestBuilder,
        limit: Duration,
        cap: usize,
    ) -> Result<Vec<u8>, HttpError> {
        let exchange = async {
            let mut response = builder.send().await.map_err(|_| HttpError::Lost)?;
            let status = response.status();
            if status.is_success() {
                // Заявленное тело больше потолка не читается: ответ всё равно отклонят, а
                // 64 МиБ впустую съедали срок запроса, и под нагрузкой вместо TooLarge выходил Lost.
                if response
                    .content_length()
                    .is_some_and(|length| length > cap as u64)
                {
                    return Err(HttpError::TooLarge);
                }
                return bounded_body(&mut response, cap).await;
            }
            let body = bounded_body(&mut response, MAX_ERROR_BYTES)
                .await
                .unwrap_or_default();
            Err(HttpError::Status {
                status: status.as_u16(),
                tag: error_tag(&body),
                locked: locked_error(&body),
            })
        };
        tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| HttpError::Lost)?
    }

    async fn json(
        &self,
        builder: reqwest::RequestBuilder,
        limit: Duration,
    ) -> Result<(Value, usize), HttpError> {
        self.json_capped(builder, limit, MAX_BODY_BYTES).await
    }

    async fn json_capped(
        &self,
        builder: reqwest::RequestBuilder,
        limit: Duration,
        cap: usize,
    ) -> Result<(Value, usize), HttpError> {
        let body = self.send(builder, limit, cap).await?;
        if body.is_empty() {
            return Ok((Value::Null, 0));
        }
        let value = decode_json(&body).map_err(|_| HttpError::Decode)?;
        Ok((value, body.len()))
    }

    // Обмен доказательства: только прямой 200 без частичного диапазона, тело отказа не читается.
    async fn send_proof(
        &self,
        builder: reqwest::RequestBuilder,
        limit: Duration,
        cap: usize,
    ) -> Result<Vec<u8>, HttpError> {
        let exchange = async {
            let mut response = builder.send().await.map_err(|_| HttpError::Lost)?;
            let status = response.status();
            if status != reqwest::StatusCode::OK
                || response
                    .headers()
                    .contains_key(reqwest::header::CONTENT_RANGE)
            {
                return Err(HttpError::Status {
                    status: status.as_u16(),
                    tag: "UnknownError".to_owned(),
                    locked: false,
                });
            }
            if response
                .content_length()
                .is_some_and(|length| length > cap as u64)
            {
                return Err(HttpError::TooLarge);
            }
            bounded_body(&mut response, cap).await
        };
        tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| HttpError::Lost)?
    }

    // Строгий разбор доказательства: ремонт суррогатов здесь изменил бы сравниваемые байты.
    async fn json_proof(
        &self,
        builder: reqwest::RequestBuilder,
        limit: Duration,
        cap: usize,
    ) -> Result<(Value, usize), HttpError> {
        let body = self.send_proof(builder, limit, cap).await?;
        let value = serde_json::from_slice(&body).map_err(|_| HttpError::Decode)?;
        Ok((value, body.len()))
    }

    pub async fn get(&self, path: &str, limit: Duration) -> Result<Value, HttpError> {
        self.get_measured(path, limit).await.map(|(value, _)| value)
    }

    /// Ответ и его размер в байтах.
    pub async fn get_measured(
        &self,
        path: &str,
        limit: Duration,
    ) -> Result<(Value, usize), HttpError> {
        self.json(self.request(Method::GET, path), limit).await
    }

    /// GET доказательства с жёстким потолком тела: превышение отсекается при чтении,
    /// до разбора; ответ — только прямой 200 без перенаправления и частичного диапазона.
    pub async fn get_bounded(
        &self,
        path: &str,
        limit: Duration,
        cap: usize,
    ) -> Result<(Value, usize), HttpError> {
        self.json_proof(
            self.request_on(&self.proof_client, Method::GET, path),
            limit,
            cap,
        )
        .await
    }

    pub async fn post(
        &self,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(self.request(Method::POST, path).json(body), limit)
            .await
            .map(|(value, _)| value)
    }

    /// `POST` без тела: прерывание схема описывает без него.
    pub async fn post_empty(&self, path: &str, limit: Duration) -> Result<Value, HttpError> {
        self.json(self.request(Method::POST, path), limit)
            .await
            .map(|(value, _)| value)
    }

    pub async fn patch(
        &self,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(self.request(Method::PATCH, path).json(body), limit)
            .await
            .map(|(value, _)| value)
    }

    pub async fn delete(
        &self,
        path: &str,
        query: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(self.request(Method::DELETE, path).query(query), limit)
            .await
            .map(|(value, _)| value)
    }

    /// Одиночная нативная мутация без следования перенаправлениям: ответ 3xx — ошибка,
    /// повтор запроса по заголовку `Location` не выполняется.
    pub async fn post_direct(
        &self,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(
            self.request_on(&self.proof_client, Method::POST, path)
                .json(body),
            limit,
        )
        .await
        .map(|(value, _)| value)
    }

    pub async fn patch_direct(
        &self,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(
            self.request_on(&self.proof_client, Method::PATCH, path)
                .json(body),
            limit,
        )
        .await
        .map(|(value, _)| value)
    }

    pub async fn delete_direct(
        &self,
        path: &str,
        query: &[(&str, &str)],
        limit: Duration,
    ) -> Result<Value, HttpError> {
        self.json(
            self.request_on(&self.proof_client, Method::DELETE, path)
                .query(query),
            limit,
        )
        .await
        .map(|(value, _)| value)
    }

    /// Сырые байты ответа, для сверки схемы.
    pub async fn bytes(&self, path: &str, limit: Duration) -> Result<Vec<u8>, HttpError> {
        self.send(self.request(Method::GET, path), limit, MAX_BODY_BYTES)
            .await
    }

    /// Открыть поток событий: срок только на заголовки, сам поток бессрочен.
    pub async fn events(&self, limit: Duration) -> Result<reqwest::Response, HttpError> {
        let response = tokio::time::timeout(limit, self.request(Method::GET, "/api/event").send())
            .await
            .map_err(|_| HttpError::Lost)?
            .map_err(|_| HttpError::Lost)?;
        if !response.status().is_success() {
            return Err(HttpError::Status {
                status: response.status().as_u16(),
                tag: "UnknownError".to_owned(),
                locked: false,
            });
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_is_an_identifier_and_never_the_message() {
        assert_eq!(
            error_tag(br#"{"_tag":"ConflictError","message":"secret text"}"#),
            "ConflictError"
        );
        assert_eq!(error_tag(r#"{"_tag":"Текст"}"#.as_bytes()), "UnknownError");
        assert_eq!(error_tag(br#"{"message":"no tag"}"#), "UnknownError");
        assert_eq!(error_tag(b"not json"), "UnknownError");
        let long = format!(r#"{{"_tag":"{}"}}"#, "A".repeat(65));
        assert_eq!(error_tag(long.as_bytes()), "UnknownError");
    }

    /// Ответ, заявивший тело больше потолка, отклоняется по заголовку: тело не читается вовсе.
    /// Сервер здесь его и не шлёт, так что чтение тела дождалось бы только срока.
    #[tokio::test]
    async fn declared_body_over_the_cap_fails_without_reading_it() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).await.unwrap();
                head.push(byte[0]);
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                MAX_BODY_BYTES + 1
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        });
        let http = Http::new(base, "password".into()).await.unwrap();
        let reply = http.get("/api/session", Duration::from_secs(60)).await;
        assert_eq!(reply, Err(HttpError::TooLarge));
        server.abort();
    }

    #[tokio::test]
    async fn debug_hides_the_password() {
        let http = Http::new("http://127.0.0.1:1".into(), "сырой-пароль".into())
            .await
            .unwrap();
        assert!(!format!("{http:?}").contains("пароль"));
    }

    #[test]
    fn a_locked_database_is_recognized_without_exposing_the_body() {
        assert!(locked_error(
            br#"{"_tag":"UnknownError","message":"Failed to execute statement"}"#
        ));
        assert!(locked_error(
            br#"{"message":"effect/sql/SqlError/LockTimeoutError"}"#
        ));
        assert!(locked_error(
            br#"{"cause":"SQLiteError: database is locked"}"#
        ));
        assert!(!locked_error(br#"{"message":"invalid request"}"#));
        assert!(!locked_error(b"not json"));
    }

    fn text(json: &str) -> String {
        let value = decode_json(format!("\"{json}\"").as_bytes()).unwrap();
        value.as_str().unwrap().to_owned()
    }

    #[test]
    fn surrogates_without_a_pair_become_the_replacement_character() {
        assert_eq!(text(r"a\ud83d"), "a\u{fffd}");
        assert_eq!(text(r"\uD83Db"), "\u{fffd}b");
        assert_eq!(text(r"\ude00"), "\u{fffd}");
        assert_eq!(text(r"\ud83d\u0041"), "\u{fffd}A");
        assert_eq!(text(r"\ud83d\ud83d\ude00"), "\u{fffd}😀");
    }

    #[test]
    fn valid_escapes_stay_untouched() {
        assert_eq!(text(r"\ud83d\ude00"), "😀");
        assert_eq!(text(r"\\ud83d"), r"\ud83d");
        assert_eq!(text(r"\\\ude00"), "\\\u{fffd}");
        assert_eq!(text(r#"\"\u0041"#), "\"A");
    }

    #[test]
    fn broken_json_stays_an_error() {
        assert!(decode_json(b"{\"a\":").is_err());
        assert!(decode_json(br#"{"a":"\ud83"#).is_err());
    }
}
