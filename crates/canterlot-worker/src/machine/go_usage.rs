//! Одно ограниченное чтение лимитов OpenCode Go по фиксированному HTTPS-адресу.
//!
//! Клиент не читает локальные источники ключа и не хранит ключ: вызывающий передаёт
//! заёмную проверенную версию на время запроса и держит аренду. Повторов, пауз и
//! планирования здесь нет, это граница хаба и диспетчера.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Deserialize;
use std::{fmt, sync::Arc, time::Duration};
use url::Url;

/// Единственный адрес чтения квоты Go.
pub const USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
/// Общий срок одного запроса и чтения тела.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Срок установки соединения.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Потолок тела успешного ответа: документированный ответ занимает сотни байт.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Верхняя граница паузы из `Retry-After`.
pub const MAX_RETRY_AFTER_SECS: u32 = 3600;
/// Длительность окна пятичасового лимита.
pub const ROLLING_WINDOW_SECS: i64 = 5 * 60 * 60;
/// Длительность недельного окна.
pub const WEEKLY_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;
/// Верхняя граница месячного окна: даже длинная предоплата сбрасывается ежемесячно.
pub const MONTHLY_WINDOW_SECS: i64 = 31 * 24 * 60 * 60;
/// Допуск на расхождение часов при проверке срока сброса и даты HTTP.
pub const CLOCK_SKEW_SECS: i64 = 5 * 60;
/// Максимальный возраст закешированного ответа HTTP 200.
pub const MAX_RESPONSE_AGE_SECS: u64 = 5 * 60;
/// Верхняя граница проверенного ключа до отправки заголовка.
pub const MAX_KEY_BYTES: usize = 4096;

type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Заёмная проверенная версия локального ключа. Без `Debug`, `Display` и владения:
/// клиент использует её только для заголовка одного запроса.
pub struct VerifiedKey<'a> {
    secret: &'a str,
}

impl<'a> VerifiedKey<'a> {
    pub fn new(secret: &'a str) -> Self {
        Self { secret }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowStatus {
    Ok,
    RateLimited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowUsage {
    pub status: WindowStatus,
    pub percent: u8,
    pub resets_at: DateTime<Utc>,
}

/// Тройка окон одного цельного чтения: без отдельных необязательных полей и без
/// придуманной серверной метки времени.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoUsage {
    pub rolling: WindowUsage,
    pub weekly: WindowUsage,
    pub monthly: WindowUsage,
}

/// Ограниченная пауза перед повтором; верхняя граница проверена при разборе.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryAfter(u32);

impl RetryAfter {
    pub fn seconds(self) -> u32 {
        self.0
    }

    pub fn duration(self) -> Duration {
        Duration::from_secs(u64::from(self.0))
    }
}

/// Причины отказа разбора и проверки чтения. Без текста ответа и сырых ошибок.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseError {
    MalformedJson,
    DuplicateField,
    InvalidShape,
    Incomplete,
    UnknownStatus,
    InvalidPercent,
    InvalidResetAt,
    StaleReset,
    ResetTooFar,
    StaleCache,
}

/// Типизированные состояния одного чтения. Ни одно не означает исчерпание лимита.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageError {
    Unavailable,
    InvalidKey,
    Unauthorized,
    AccessNotConfirmed,
    RateLimited {
        retry_after: Option<RetryAfter>,
    },
    Redirect,
    ServerError {
        status: u16,
        retry_after: Option<RetryAfter>,
    },
    Network,
    Timeout,
    ResponseTooLarge,
    InvalidResponse(ResponseError),
    UnexpectedStatus(u16),
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("go usage transport unavailable"),
            Self::InvalidKey => f.write_str("go usage key invalid"),
            Self::Unauthorized => f.write_str("go usage key rejected"),
            Self::AccessNotConfirmed => f.write_str("go usage access not confirmed"),
            Self::RateLimited { .. } => f.write_str("go usage rate limited"),
            Self::Redirect => f.write_str("go usage redirect refused"),
            Self::ServerError { status, .. } => write!(f, "go usage server error {status}"),
            Self::Network => f.write_str("go usage network error"),
            Self::Timeout => f.write_str("go usage request timed out"),
            Self::ResponseTooLarge => f.write_str("go usage response too large"),
            Self::InvalidResponse(_) => f.write_str("go usage response invalid"),
            Self::UnexpectedStatus(status) => write!(f, "go usage unexpected status {status}"),
        }
    }
}

impl std::error::Error for UsageError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TransportLimits {
    timeout: Duration,
    connect_timeout: Duration,
    max_body_bytes: usize,
}

impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            timeout: REQUEST_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
            max_body_bytes: MAX_BODY_BYTES,
        }
    }
}

/// Клиент одного чтения. Адрес фиксирован, публичной подмены адреса нет.
pub struct GoUsageClient {
    endpoint: Url,
    limits: TransportLimits,
    clock: Clock,
}

impl GoUsageClient {
    pub fn new() -> Result<Self, UsageError> {
        Self::build(
            Url::parse(USAGE_URL).map_err(|_| UsageError::Unavailable)?,
            TransportLimits::default(),
            Arc::new(Utc::now),
        )
    }

    fn build(endpoint: Url, limits: TransportLimits, clock: Clock) -> Result<Self, UsageError> {
        Ok(Self {
            endpoint,
            limits,
            clock,
        })
    }

    pub async fn fetch(&self, key: VerifiedKey<'_>) -> Result<GoUsage, UsageError> {
        if !valid_key(key.secret) {
            return Err(UsageError::InvalidKey);
        }
        let mut authorization =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", key.secret))
                .map_err(|_| UsageError::InvalidKey)?;
        authorization.set_sensitive(true);
        let clock = Arc::clone(&self.clock);
        let limits = self.limits;
        let endpoint = self.endpoint.clone();
        let client = crate::tls::client_builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(limits.connect_timeout)
            .build()
            .map_err(|_| UsageError::Unavailable)?;
        let exchange = async move {
            let mut response = client
                .get(endpoint)
                .header(reqwest::header::AUTHORIZATION, authorization)
                .header(reqwest::header::CACHE_CONTROL, "no-cache, no-store")
                .send()
                .await
                .map_err(map_reqwest_error)?;
            let status = response.status();
            if status.is_redirection() {
                return Err(UsageError::Redirect);
            }
            let headers = response.headers().clone();
            if status != reqwest::StatusCode::OK {
                return Err(classify_status(status.as_u16(), &headers, (clock)()));
            }
            if response
                .content_length()
                .is_some_and(|length| length > limits.max_body_bytes as u64)
            {
                return Err(UsageError::ResponseTooLarge);
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(map_reqwest_error)? {
                if body.len().saturating_add(chunk.len()) > limits.max_body_bytes {
                    return Err(UsageError::ResponseTooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            let now = (clock)();
            check_cache_freshness(&headers, now)?;
            parse_usage(&body, now)
        };
        tokio::time::timeout(limits.timeout, exchange)
            .await
            .map_err(|_| UsageError::Timeout)?
    }
}

pub fn parse_usage(body: &[u8], now: DateTime<Utc>) -> Result<GoUsage, UsageError> {
    let root: JsonValue =
        serde_json::from_slice(body).map_err(|_| invalid(ResponseError::MalformedJson))?;
    let root_fields = object_fields(&root, &["usage"])?;
    let usage_fields = object_fields(root_fields[0], &["rolling", "weekly", "monthly"])?;
    let rolling = parse_window(usage_fields[0], now, ROLLING_WINDOW_SECS)?;
    let weekly = parse_window(usage_fields[1], now, WEEKLY_WINDOW_SECS)?;
    let monthly = parse_window(usage_fields[2], now, MONTHLY_WINDOW_SECS)?;
    Ok(GoUsage {
        rolling,
        weekly,
        monthly,
    })
}

enum JsonValue {
    Number(serde_json::Number),
    String(String),
    Object(Vec<(String, JsonValue)>),
    Other,
}

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> serde::de::Visitor<'de> for JsonVisitor {
    type Value = JsonValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("json value")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::Other)
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(serde_json::Number::from_f64(value).map_or(JsonValue::Other, JsonValue::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::String(value))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(JsonValue::Other)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while sequence.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(JsonValue::Other)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        let mut entries = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, JsonValue>()? {
            entries.push((key, value));
        }
        Ok(JsonValue::Object(entries))
    }
}

fn invalid(kind: ResponseError) -> UsageError {
    UsageError::InvalidResponse(kind)
}

fn object_fields<'a>(
    value: &'a JsonValue,
    expected: &[&'static str],
) -> Result<Vec<&'a JsonValue>, UsageError> {
    let JsonValue::Object(entries) = value else {
        return Err(invalid(ResponseError::InvalidShape));
    };
    let mut slots: Vec<Option<&'a JsonValue>> = vec![None; expected.len()];
    for (key, value) in entries {
        let Some(index) = expected.iter().position(|name| *name == key.as_str()) else {
            return Err(invalid(ResponseError::InvalidShape));
        };
        if slots[index].is_some() {
            return Err(invalid(ResponseError::DuplicateField));
        }
        slots[index] = Some(value);
    }
    let mut fields = Vec::with_capacity(expected.len());
    for slot in slots {
        let Some(value) = slot else {
            return Err(invalid(ResponseError::Incomplete));
        };
        fields.push(value);
    }
    Ok(fields)
}

fn parse_window(
    value: &JsonValue,
    now: DateTime<Utc>,
    window_secs: i64,
) -> Result<WindowUsage, UsageError> {
    let fields = object_fields(value, &["status", "percent", "resetsAt"])?;
    let status = match fields[0] {
        JsonValue::String(text) if text == "ok" => WindowStatus::Ok,
        JsonValue::String(text) if text == "rate-limited" => WindowStatus::RateLimited,
        _ => return Err(invalid(ResponseError::UnknownStatus)),
    };
    let percent = match fields[1] {
        JsonValue::Number(number) => match number.as_u64() {
            Some(value) if value <= 100 => value as u8,
            _ => return Err(invalid(ResponseError::InvalidPercent)),
        },
        _ => return Err(invalid(ResponseError::InvalidPercent)),
    };
    let resets_at = match fields[2] {
        JsonValue::String(text) => parse_reset_at(text)?,
        _ => return Err(invalid(ResponseError::InvalidResetAt)),
    };
    if resets_at <= now {
        return Err(invalid(ResponseError::StaleReset));
    }
    let limit = now + chrono::Duration::seconds(window_secs + CLOCK_SKEW_SECS);
    if resets_at > limit {
        return Err(invalid(ResponseError::ResetTooFar));
    }
    Ok(WindowUsage {
        status,
        percent,
        resets_at,
    })
}

fn parse_reset_at(text: &str) -> Result<DateTime<Utc>, UsageError> {
    if !strict_rfc3339_shape(text) {
        return Err(invalid(ResponseError::InvalidResetAt));
    }
    DateTime::parse_from_rfc3339(text)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|_| invalid(ResponseError::InvalidResetAt))
}

fn strict_rfc3339_shape(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return false;
    }
    for (index, byte) in bytes[..19].iter().enumerate() {
        let ok = match index {
            4 | 7 => *byte == b'-',
            10 => *byte == b'T',
            13 | 16 => *byte == b':',
            _ => byte.is_ascii_digit(),
        };
        if !ok {
            return false;
        }
    }
    let mut index = 19;
    if bytes[index] == b'.' {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    let rest = &bytes[index..];
    if rest.len() == 1 {
        return rest[0] == b'Z';
    }
    if rest.len() != 6 {
        return false;
    }
    let sign = rest[0];
    if sign != b'+' && sign != b'-' {
        return false;
    }
    rest[1].is_ascii_digit()
        && rest[2].is_ascii_digit()
        && rest[3] == b':'
        && rest[4].is_ascii_digit()
        && rest[5].is_ascii_digit()
}

fn valid_key(secret: &str) -> bool {
    !secret.is_empty()
        && secret.len() <= MAX_KEY_BYTES
        && secret.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn map_reqwest_error(error: reqwest::Error) -> UsageError {
    if error.is_timeout() {
        UsageError::Timeout
    } else {
        UsageError::Network
    }
}

fn classify_status(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    now: DateTime<Utc>,
) -> UsageError {
    match status {
        401 => UsageError::Unauthorized,
        403 => UsageError::AccessNotConfirmed,
        429 => UsageError::RateLimited {
            retry_after: parse_retry_after(headers, now),
        },
        500..=599 => UsageError::ServerError {
            status,
            retry_after: parse_retry_after(headers, now),
        },
        _ => UsageError::UnexpectedStatus(status),
    }
}

fn check_cache_freshness(
    headers: &reqwest::header::HeaderMap,
    now: DateTime<Utc>,
) -> Result<(), UsageError> {
    if let Some(value) = single_header(headers, "age")? {
        let text = value
            .to_str()
            .map_err(|_| invalid(ResponseError::StaleCache))?;
        let age = parse_age(text).ok_or_else(|| invalid(ResponseError::StaleCache))?;
        if age > MAX_RESPONSE_AGE_SECS {
            return Err(invalid(ResponseError::StaleCache));
        }
    }
    if let Some(value) = single_header(headers, "date")? {
        let text = value
            .to_str()
            .map_err(|_| invalid(ResponseError::StaleCache))?;
        let date = parse_http_date(text).ok_or_else(|| invalid(ResponseError::StaleCache))?;
        let skew = chrono::Duration::seconds(CLOCK_SKEW_SECS);
        if date < now - skew || date > now + skew {
            return Err(invalid(ResponseError::StaleCache));
        }
    }
    Ok(())
}

fn single_header<'a>(
    headers: &'a reqwest::header::HeaderMap,
    name: &str,
) -> Result<Option<&'a reqwest::header::HeaderValue>, UsageError> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(invalid(ResponseError::StaleCache));
    }
    Ok(Some(value))
}

fn parse_age(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(text.bytes().fold(0u64, |value, byte| {
        value
            .saturating_mul(10)
            .saturating_add(u64::from(byte - b'0'))
    }))
}

fn parse_http_date(text: &str) -> Option<DateTime<Utc>> {
    if !text.is_ascii() || text.len() != 29 || !text.ends_with(" GMT") {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(text, "%a, %d %b %Y %H:%M:%S GMT").ok()?;
    Some(naive.and_utc())
}

fn parse_retry_after(
    headers: &reqwest::header::HeaderMap,
    now: DateTime<Utc>,
) -> Option<RetryAfter> {
    let text = headers.get("retry-after")?.to_str().ok()?.trim();
    if text.is_empty() {
        return None;
    }
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds = text.bytes().fold(0u64, |value, byte| {
            value
                .saturating_mul(10)
                .saturating_add(u64::from(byte - b'0'))
        });
        let seconds = seconds.min(u64::from(MAX_RETRY_AFTER_SECS)) as u32;
        return Some(RetryAfter(seconds));
    }
    let date = parse_http_date(text)?;
    let max = now + chrono::Duration::seconds(i64::from(MAX_RETRY_AFTER_SECS));
    if date >= max {
        Some(RetryAfter(MAX_RETRY_AFTER_SECS))
    } else if date <= now {
        Some(RetryAfter(0))
    } else {
        let elapsed = date.signed_duration_since(now);
        let whole = elapsed.num_seconds();
        let seconds = if elapsed > chrono::Duration::seconds(whole) {
            whole + 1
        } else {
            whole
        };
        Some(RetryAfter(seconds as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, oneshot};
    use url::Url;

    const NOW_TEXT: &str = "2026-12-17T12:00:00Z";
    const VALID_JSON: &str = r#"{
        "usage": {
            "rolling": {"status": "ok", "percent": 0, "resetsAt": "2026-12-17T17:00:00.000Z"},
            "weekly": {"status": "ok", "percent": 30, "resetsAt": "2026-12-21T00:00:00.000Z"},
            "monthly": {"status": "ok", "percent": 50, "resetsAt": "2027-01-01T00:00:00.000Z"}
        }
    }"#;

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        utc(NOW_TEXT)
    }

    fn http_date(at: DateTime<Utc>) -> String {
        at.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
    }

    fn atomic_clock(at: DateTime<Utc>) -> Arc<AtomicI64> {
        Arc::new(AtomicI64::new(at.timestamp_millis()))
    }

    fn client_to_clock(server: &TestServer, clock: Arc<AtomicI64>) -> GoUsageClient {
        GoUsageClient::build(
            server.url("/inference/go/v1/usage"),
            TransportLimits::default(),
            Arc::new(move || {
                let millis = clock.load(Ordering::SeqCst);
                DateTime::<Utc>::from_timestamp_millis(millis).unwrap()
            }),
        )
        .unwrap()
    }

    #[test]
    fn documented_nested_shape_parses_all_three_windows_with_zero() {
        let usage = parse_usage(VALID_JSON.as_bytes(), now()).expect("documented usage response");
        assert_eq!(
            usage,
            GoUsage {
                rolling: WindowUsage {
                    status: WindowStatus::Ok,
                    percent: 0,
                    resets_at: utc("2026-12-17T17:00:00Z"),
                },
                weekly: WindowUsage {
                    status: WindowStatus::Ok,
                    percent: 30,
                    resets_at: utc("2026-12-21T00:00:00Z"),
                },
                monthly: WindowUsage {
                    status: WindowStatus::Ok,
                    percent: 50,
                    resets_at: utc("2027-01-01T00:00:00Z"),
                },
            }
        );
    }

    #[test]
    fn rate_limited_99_and_ok_100_stay_independent() {
        let body = r#"{"usage":{
            "rolling":{"status":"rate-limited","percent":99,"resetsAt":"2026-12-17T17:00:00.000Z"},
            "weekly":{"status":"ok","percent":100,"resetsAt":"2026-12-21T00:00:00Z"},
            "monthly":{"status":"rate-limited","percent":100,"resetsAt":"2027-01-01T00:00:00Z"}
        }}"#;
        let usage = parse_usage(body.as_bytes(), now()).expect("valid independent statuses");
        assert_eq!(usage.rolling.status, WindowStatus::RateLimited);
        assert_eq!(usage.rolling.percent, 99);
        assert_eq!(usage.weekly.status, WindowStatus::Ok);
        assert_eq!(usage.weekly.percent, 100);
        assert_eq!(usage.monthly.status, WindowStatus::RateLimited);
        assert_eq!(usage.monthly.percent, 100);
    }

    #[test]
    fn reset_timestamps_are_strict_rfc3339_and_normalized_to_utc() {
        let offset = r#"{"usage":{
            "rolling":{"status":"ok","percent":1,"resetsAt":"2026-12-17T18:30:00.123+02:00"},
            "weekly":{"status":"ok","percent":2,"resetsAt":"2026-12-21T00:00:00Z"},
            "monthly":{"status":"ok","percent":3,"resetsAt":"2027-01-01T00:00:00.000Z"}
        }}"#;
        let usage = parse_usage(offset.as_bytes(), now()).expect("offset timestamp");
        assert_eq!(usage.rolling.resets_at, utc("2026-12-17T16:30:00.123Z"));

        for bad in [
            "2026-12-17T17:00:00",
            "2026-02-30T17:00:00Z",
            "2026-12-17 17:00:00Z",
            "2027-01-01",
            "not-a-date",
        ] {
            let body = VALID_JSON.replace("2026-12-17T17:00:00.000Z", bad);
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::InvalidResetAt)),
                "{bad}"
            );
        }
    }

    #[test]
    fn percent_is_strictly_an_integer_in_range() {
        for bad in ["30.0", "-1", "101", "\"30\"", "true", "null", "1e2"] {
            let body = VALID_JSON.replace("\"percent\": 30", &format!("\"percent\": {bad}"));
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::InvalidPercent)),
                "{bad}"
            );
        }
        for good in [0u8, 1, 99, 100] {
            let body = VALID_JSON.replace("\"percent\": 30", &format!("\"percent\": {good}"));
            let usage = parse_usage(body.as_bytes(), now()).expect("valid percent boundary");
            assert_eq!(usage.weekly.percent, good);
        }
    }

    #[test]
    fn unknown_status_is_rejected() {
        for bad in ["limited", "OK", "", "rate_limited"] {
            let body = VALID_JSON.replace("\"status\": \"ok\"", &format!("\"status\": \"{bad}\""));
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::UnknownStatus)),
                "{bad}"
            );
        }
        let body = VALID_JSON.replace("\"status\": \"ok\"", "\"status\": 1");
        assert_eq!(
            parse_usage(body.as_bytes(), now()),
            Err(UsageError::InvalidResponse(ResponseError::UnknownStatus))
        );
    }

    #[test]
    fn missing_or_partial_windows_are_rejected_instead_of_zeroed() {
        let cases = [
            r#"{"usage":{"rolling":{"status":"ok","percent":0,"resetsAt":"2026-12-17T17:00:00Z"},"weekly":{"status":"ok","percent":30,"resetsAt":"2026-12-21T00:00:00Z"}}}"#.to_owned(),
            r#"{"usage":{"rolling":{"status":"ok","percent":0,"resetsAt":"2026-12-17T17:00:00Z"},"monthly":{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00Z"}}}"#.to_owned(),
            r#"{"usage":{"weekly":{"status":"ok","percent":30,"resetsAt":"2026-12-21T00:00:00Z"},"monthly":{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00Z"}}}"#.to_owned(),
            "{}".to_owned(),
            r#"{"usage":{}}"#.to_owned(),
            r#"{"usage":{"rolling":{"percent":0,"resetsAt":"2026-12-17T17:00:00Z"},"weekly":{"status":"ok","percent":30,"resetsAt":"2026-12-21T00:00:00Z"},"monthly":{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00Z"}}}"#.to_owned(),
            VALID_JSON.replace("\"percent\": 30, ", ""),
            VALID_JSON.replace(", \"resetsAt\": \"2026-12-21T00:00:00.000Z\"", ""),
        ];
        for body in cases {
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::Incomplete)),
                "{body}"
            );
        }
    }

    #[test]
    fn malformed_json_is_rejected() {
        for bad in ["", "{", "not json", r#"{"usage":}"#] {
            assert_eq!(
                parse_usage(bad.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::MalformedJson)),
                "{bad}"
            );
        }
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        let inner = VALID_JSON
            .trim()
            .strip_prefix('{')
            .unwrap()
            .strip_suffix('}')
            .unwrap()
            .trim();
        let duplicate_usage = format!("{{{inner},{inner}}}");
        let duplicate_window = VALID_JSON.replace(
            "\"weekly\": {\"status\": \"ok\", \"percent\": 30, \"resetsAt\": \"2026-12-21T00:00:00.000Z\"}",
            "\"weekly\": {\"status\": \"ok\", \"percent\": 30, \"resetsAt\": \"2026-12-21T00:00:00.000Z\"}, \"weekly\": {\"status\": \"ok\", \"percent\": 30, \"resetsAt\": \"2026-12-21T00:00:00.000Z\"}",
        );
        let duplicate_field = VALID_JSON.replace(
            "\"status\": \"ok\", \"percent\": 30",
            "\"status\": \"ok\", \"status\": \"ok\", \"percent\": 30",
        );
        for body in [duplicate_usage, duplicate_window, duplicate_field] {
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::DuplicateField)),
                "{body}"
            );
        }
    }

    #[test]
    fn unknown_or_mistyped_shape_is_rejected() {
        let cases = [
            "[]".to_owned(),
            "null".to_owned(),
            "\"usage\"".to_owned(),
            r#"{"usage":[]}"#.to_owned(),
            r#"{"usage":null}"#.to_owned(),
            r#"{"usage":{"rolling":null,"weekly":{"status":"ok","percent":30,"resetsAt":"2026-12-21T00:00:00Z"},"monthly":{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00Z"}}}"#.to_owned(),
            VALID_JSON.replace("\"usage\": {", "\"extra\": 1, \"usage\": {"),
            VALID_JSON.replace("\"percent\": 30", "\"percent\": 30, \"extra\": 1"),
        ];
        for body in cases {
            assert_eq!(
                parse_usage(body.as_bytes(), now()),
                Err(UsageError::InvalidResponse(ResponseError::InvalidShape)),
                "{body}"
            );
        }
    }

    #[test]
    fn reset_must_be_strictly_future_and_within_window_plus_clock_skew() {
        let fixed_now = now();

        let stale = VALID_JSON.replace("2026-12-17T17:00:00.000Z", NOW_TEXT);
        assert_eq!(
            parse_usage(stale.as_bytes(), fixed_now),
            Err(UsageError::InvalidResponse(ResponseError::StaleReset))
        );
        let expired = VALID_JSON.replace("2026-12-17T17:00:00.000Z", "2026-12-17T11:59:59.999Z");
        assert_eq!(
            parse_usage(expired.as_bytes(), fixed_now),
            Err(UsageError::InvalidResponse(ResponseError::StaleReset))
        );

        let fresh_boundary =
            VALID_JSON.replace("2026-12-17T17:00:00.000Z", "2026-12-17T12:00:00.001Z");
        let usage = parse_usage(fresh_boundary.as_bytes(), fixed_now).expect("one ms after now");
        assert_eq!(usage.rolling.resets_at, utc("2026-12-17T12:00:00.001Z"));

        let ancient = VALID_JSON.replace("2027-01-01T00:00:00.000Z", "0001-01-01T00:00:00Z");
        assert_eq!(
            parse_usage(ancient.as_bytes(), fixed_now),
            Err(UsageError::InvalidResponse(ResponseError::StaleReset))
        );
        let far_future = VALID_JSON.replace("2027-01-01T00:00:00.000Z", "9999-12-31T23:59:59.999Z");
        assert_eq!(
            parse_usage(far_future.as_bytes(), fixed_now),
            Err(UsageError::InvalidResponse(ResponseError::ResetTooFar))
        );

        for (name, needle, window_secs) in [
            ("rolling", "2026-12-17T17:00:00.000Z", ROLLING_WINDOW_SECS),
            ("weekly", "2026-12-21T00:00:00.000Z", WEEKLY_WINDOW_SECS),
            ("monthly", "2027-01-01T00:00:00.000Z", MONTHLY_WINDOW_SECS),
        ] {
            let at_upper = fixed_now + chrono::Duration::seconds(window_secs + CLOCK_SKEW_SECS);
            let upper_text = at_upper.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let body = VALID_JSON.replace(needle, &upper_text);
            parse_usage(body.as_bytes(), fixed_now)
                .unwrap_or_else(|error| panic!("{name} at upper bound: {error:?}"));

            let beyond = at_upper + chrono::Duration::milliseconds(1);
            let beyond_text = beyond.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let body = VALID_JSON.replace(needle, &beyond_text);
            assert_eq!(
                parse_usage(body.as_bytes(), fixed_now),
                Err(UsageError::InvalidResponse(ResponseError::ResetTooFar)),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn http_cache_freshness_rejects_stale_200_and_allows_no_date() {
        let fixed_now = now();
        let skew = chrono::Duration::seconds(CLOCK_SKEW_SECS);
        let date_now = http_date(fixed_now);
        let date_edge_old = http_date(fixed_now - skew);
        let date_stale = http_date(fixed_now - skew - chrono::Duration::seconds(1));
        let date_future_skew = http_date(fixed_now + skew + chrono::Duration::seconds(1));
        let age_edge = MAX_RESPONSE_AGE_SECS.to_string();
        let age_stale = (MAX_RESPONSE_AGE_SECS + 1).to_string();

        let cases = vec![
            (vec![], None),
            (vec![("date", date_now.as_str()), ("age", "0")], None),
            (
                vec![("date", date_edge_old.as_str()), ("age", age_edge.as_str())],
                None,
            ),
            (
                vec![("age", age_stale.as_str())],
                Some(UsageError::InvalidResponse(ResponseError::StaleCache)),
            ),
            (
                vec![("date", date_stale.as_str())],
                Some(UsageError::InvalidResponse(ResponseError::StaleCache)),
            ),
            (
                vec![("date", date_future_skew.as_str())],
                Some(UsageError::InvalidResponse(ResponseError::StaleCache)),
            ),
        ];
        for (index, (headers, expected)) in cases.into_iter().enumerate() {
            let (server, _rx) =
                reply_once(http_reply("200 OK", &headers, VALID_JSON.as_bytes())).await;
            let result = client_to(&server)
                .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
                .await;
            match expected {
                Some(error) => assert_eq!(result, Err(error), "case {index}"),
                None => {
                    let usage = result.unwrap_or_else(|error| panic!("case {index}: {error:?}"));
                    assert_eq!(usage.rolling.percent, 0);
                }
            }
        }
    }

    #[tokio::test]
    async fn ambiguous_or_malformed_cache_headers_are_rejected() {
        let fixed_now = now();
        let date_now = http_date(fixed_now);
        let date_stale = http_date(fixed_now - chrono::Duration::seconds(CLOCK_SKEW_SECS + 1));
        let age_stale = (MAX_RESPONSE_AGE_SECS + 1).to_string();
        let cases = vec![
            (vec![("age", "0"), ("age", "0")], "duplicate valid age"),
            (
                vec![("age", "0"), ("age", age_stale.as_str())],
                "second stale age",
            ),
            (
                vec![("date", date_now.as_str()), ("date", date_now.as_str())],
                "duplicate valid date",
            ),
            (
                vec![("date", date_now.as_str()), ("date", date_stale.as_str())],
                "second stale date",
            ),
            (vec![("age", "not-a-number")], "malformed age"),
            (vec![("date", "not-a-date")], "malformed date"),
        ];
        for (index, (headers, label)) in cases.into_iter().enumerate() {
            let (server, _rx) =
                reply_once(http_reply("200 OK", &headers, VALID_JSON.as_bytes())).await;
            let result = client_to(&server)
                .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
                .await;
            assert_eq!(
                result,
                Err(UsageError::InvalidResponse(ResponseError::StaleCache)),
                "{label} case {index}"
            );
        }
    }

    #[tokio::test]
    async fn reset_that_elapses_during_body_streaming_is_stale() {
        let start = now();
        let clock = atomic_clock(start);
        let server_clock = Arc::clone(&clock);
        let body = VALID_JSON.replace("2026-12-17T17:00:00.000Z", "2026-12-17T12:00:01.000Z");
        let body_len = body.len();
        let split = body_len / 2;
        let (head_body, tail_body) = body.split_at(split);
        let head_body = head_body.to_owned();
        let tail_body = tail_body.to_owned();
        let server = spawn_server(move |listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_request_head(&mut stream).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {body_len}\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(head_body.as_bytes()).await;
                let _ = stream.flush().await;
                server_clock.store(
                    (start + chrono::Duration::seconds(2)).timestamp_millis(),
                    Ordering::SeqCst,
                );
                let _ = stream.write_all(tail_body.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        let client = client_to_clock(&server, clock);
        let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
        assert_eq!(
            result,
            Err(UsageError::InvalidResponse(ResponseError::StaleReset))
        );
    }

    #[tokio::test]
    async fn stale_date_at_completion_is_rejected() {
        let start = now();
        let clock = atomic_clock(start);
        let server_clock = Arc::clone(&clock);
        let body = VALID_JSON.as_bytes().to_vec();
        let body_len = body.len();
        let split = body_len / 2;
        let head_body = body[..split].to_vec();
        let tail_body = body[split..].to_vec();
        let date = http_date(start);
        let server = spawn_server(move |listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_request_head(&mut stream).await;
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ndate: {date}\r\ncontent-length: {body_len}\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&head_body).await;
                let _ = stream.flush().await;
                server_clock.store(
                    (start + chrono::Duration::seconds(CLOCK_SKEW_SECS + 1)).timestamp_millis(),
                    Ordering::SeqCst,
                );
                let _ = stream.write_all(&tail_body).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        let client = client_to_clock(&server, clock);
        let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
        assert_eq!(
            result,
            Err(UsageError::InvalidResponse(ResponseError::StaleCache))
        );
    }

    #[tokio::test]
    async fn retry_after_date_is_relative_to_error_receipt() {
        let start = now();
        let receipt = start + chrono::Duration::seconds(10);
        let clock = atomic_clock(start);
        let server_clock = Arc::clone(&clock);
        let retry_date = http_date(start + chrono::Duration::seconds(60));
        let server = spawn_server(move |listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_request_head(&mut stream).await;
                server_clock.store(receipt.timestamp_millis(), Ordering::SeqCst);
                let reply = http_reply(
                    "429 Too Many Requests",
                    &[("retry-after", retry_date.as_str())],
                    b"",
                );
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        let client = client_to_clock(&server, clock);
        let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
        assert_eq!(
            result,
            Err(UsageError::RateLimited {
                retry_after: Some(RetryAfter(50)),
            })
        );
    }

    #[tokio::test]
    async fn retry_after_short_positive_fractional_delay_rounds_up() {
        let start = utc("2026-12-17T12:00:00.500Z");
        let clock = atomic_clock(start);
        let retry_date = http_date(utc("2026-12-17T12:00:02Z"));
        let reply = http_reply(
            "429 Too Many Requests",
            &[("retry-after", retry_date.as_str())],
            b"",
        );
        let (server, _rx) = reply_once(reply).await;
        let client = client_to_clock(&server, clock);
        let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
        assert_eq!(
            result,
            Err(UsageError::RateLimited {
                retry_after: Some(RetryAfter(2)),
            })
        );
    }

    struct TestServer {
        addr: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl TestServer {
        fn url(&self, path: &str) -> Url {
            Url::parse(&format!("http://{}{}", self.addr, path)).unwrap()
        }
    }

    async fn spawn_server<F, Fut>(handler: F) -> TestServer
    where
        F: FnOnce(tokio::net::TcpListener) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(handler(listener));
        TestServer { addr, task }
    }

    async fn read_request_head(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while head.len() < 64 * 1024 {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    head.extend_from_slice(&chunk[..read]);
                    if head.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        head
    }

    fn http_reply(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut reply = format!("HTTP/1.1 {status}\r\n");
        for (name, value) in headers {
            reply.push_str(&format!("{name}: {value}\r\n"));
        }
        reply.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        ));
        let mut bytes = reply.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    async fn reply_once(reply: Vec<u8>) -> (TestServer, oneshot::Receiver<Vec<u8>>) {
        let (tx, rx) = oneshot::channel();
        let server = spawn_server(move |listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let head = read_request_head(&mut stream).await;
                let _ = tx.send(head);
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        (server, rx)
    }

    async fn reply_and_hold(reply_tail: Vec<u8>) -> TestServer {
        spawn_server(move |listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_request_head(&mut stream).await;
                let _ = stream.write_all(&reply_tail).await;
                let _ = stream.flush().await;
                std::future::pending::<()>().await;
            }
        })
        .await
    }

    async fn close_without_reply() -> TestServer {
        spawn_server(|listener| async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let _ = read_request_head(&mut stream).await;
            }
        })
        .await
    }

    fn client_to(server: &TestServer) -> GoUsageClient {
        client_to_with(server, TransportLimits::default())
    }

    fn client_to_with(server: &TestServer, limits: TransportLimits) -> GoUsageClient {
        GoUsageClient::build(server.url("/inference/go/v1/usage"), limits, Arc::new(now)).unwrap()
    }

    #[tokio::test]
    async fn synthetic_transport_sends_fixed_get_once_with_borrowed_bearer_and_no_body() {
        assert_eq!(USAGE_URL, "https://opencode.ai/inference/go/v1/usage");
        let public = GoUsageClient::new().expect("fixed production client");
        assert_eq!(public.endpoint.as_str(), USAGE_URL);
        assert_eq!(public.limits, TransportLimits::default());
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(10));
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(5));
        assert_eq!(MAX_BODY_BYTES, 16 * 1024);
        assert_eq!(MAX_RETRY_AFTER_SECS, 3600);
        assert_eq!(ROLLING_WINDOW_SECS, 5 * 60 * 60);
        assert_eq!(WEEKLY_WINDOW_SECS, 7 * 24 * 60 * 60);
        assert_eq!(MONTHLY_WINDOW_SECS, 31 * 24 * 60 * 60);
        assert_eq!(CLOCK_SKEW_SECS, 300);
        assert_eq!(MAX_RESPONSE_AGE_SECS, 300);

        let (server, rx) = reply_once(http_reply(
            "200 OK",
            &[("content-type", "application/json")],
            VALID_JSON.as_bytes(),
        ))
        .await;
        let client = client_to(&server);
        let usage = client
            .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
            .await
            .expect("valid synthetic usage response");
        assert_eq!(usage.rolling.percent, 0);

        let head = String::from_utf8(rx.await.expect("captured request head"))
            .expect("ascii request head");
        let request_line = head.lines().next().expect("request line");
        assert_eq!(request_line, "GET /inference/go/v1/usage HTTP/1.1");
        assert!(!request_line.contains('?'));
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer synthetic-key-marker"));
        assert!(lower.contains("cache-control: no-cache, no-store"));
        assert!(!lower.contains("content-length"));
        assert!(!lower.contains("transfer-encoding"));
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let server = spawn_server(move |listener| async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let head = read_request_head(&mut stream).await;
                let _ = tx.send(head);
                let reply = http_reply("302 Found", &[("location", "/redirected")], b"marker");
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            }
        })
        .await;
        let client = client_to(&server);
        let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
        assert_eq!(result, Err(UsageError::Redirect));
        let mut requests = Vec::new();
        while let Ok(head) = rx.try_recv() {
            requests.push(head);
        }
        assert_eq!(
            requests.len(),
            1,
            "redirect response must stop after one request"
        );
        assert!(String::from_utf8_lossy(&requests[0]).starts_with("GET /inference/go/v1/usage "));
    }

    #[tokio::test]
    async fn bounded_streaming_rejects_declared_and_chunked_oversize() {
        let limits = TransportLimits {
            timeout: Duration::from_millis(500),
            connect_timeout: Duration::from_millis(500),
            max_body_bytes: 64,
        };
        let declared =
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 65\r\n\r\n"
                .to_vec();
        let server = reply_and_hold(declared).await;
        let result = client_to_with(&server, limits)
            .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
            .await;
        assert_eq!(result, Err(UsageError::ResponseTooLarge));

        let header = concat!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n",
            "transfer-encoding: chunked\r\n\r\n"
        );
        let mut chunked = header.as_bytes().to_vec();
        let chunk = vec![b' '; 128];
        chunked.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        chunked.extend_from_slice(&chunk);
        chunked.extend_from_slice(b"\r\n");
        let server = reply_and_hold(chunked).await;
        let result = client_to_with(&server, limits)
            .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
            .await;
        assert_eq!(result, Err(UsageError::ResponseTooLarge));
    }

    #[tokio::test]
    async fn timeout_and_network_failures_are_distinct_and_bounded() {
        let limits = TransportLimits {
            timeout: Duration::from_millis(200),
            connect_timeout: Duration::from_millis(200),
            max_body_bytes: MAX_BODY_BYTES,
        };
        let silent = reply_and_hold(Vec::new()).await;
        let result = client_to_with(&silent, limits)
            .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
            .await;
        assert_eq!(result, Err(UsageError::Timeout));

        let closed = close_without_reply().await;
        let result = client_to(&closed)
            .fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER"))
            .await;
        assert_eq!(result, Err(UsageError::Network));
    }

    #[tokio::test]
    async fn http_status_classification_and_retry_after_bounds() {
        let cases = vec![
            ("401 Unauthorized", vec![], UsageError::Unauthorized),
            ("403 Forbidden", vec![], UsageError::AccessNotConfirmed),
            (
                "429 Too Many Requests",
                vec![("retry-after", "120")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(120)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "9999999")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(MAX_RETRY_AFTER_SECS)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "soon")],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "-1")],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "500 Internal Server Error",
                vec![],
                UsageError::ServerError {
                    status: 500,
                    retry_after: None,
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "Thu, 17 Dec 2026 13:00:00 GMT")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(MAX_RETRY_AFTER_SECS)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "Fri, 18 Dec 2026 12:00:00 GMT")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(MAX_RETRY_AFTER_SECS)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "Thu, 17 Dec 2026 11:59:00 GMT")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(0)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "Thu, 17 Dec 2026 13:00:00 UTC")],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "999999999999999999999999999999999999")],
                UsageError::RateLimited {
                    retry_after: Some(RetryAfter(MAX_RETRY_AFTER_SECS)),
                },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "")],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "429 Too Many Requests",
                vec![("retry-after", "+30")],
                UsageError::RateLimited { retry_after: None },
            ),
            (
                "503 Service Unavailable",
                vec![("retry-after", "30")],
                UsageError::ServerError {
                    status: 503,
                    retry_after: Some(RetryAfter(30)),
                },
            ),
            (
                "503 Service Unavailable",
                vec![("retry-after", "Thu, 17 Dec 2026 12:02:00 GMT")],
                UsageError::ServerError {
                    status: 503,
                    retry_after: Some(RetryAfter(120)),
                },
            ),
            (
                "200 OK",
                vec![],
                UsageError::InvalidResponse(ResponseError::MalformedJson),
            ),
            ("204 No Content", vec![], UsageError::UnexpectedStatus(204)),
        ];
        for (status, headers, expected) in cases {
            let reply = http_reply(status, &headers, b"SYNTHETIC-BODY-MARKER");
            let (server, _rx) = reply_once(reply).await;
            let client = client_to(&server);
            let result = client.fetch(VerifiedKey::new("SYNTHETIC-KEY-MARKER")).await;
            assert_eq!(result, Err(expected), "{status}");
        }
    }

    #[tokio::test]
    async fn empty_whitespace_long_and_control_keys_are_refused_before_any_request() {
        let (server, mut rx) = reply_once(http_reply("200 OK", &[], VALID_JSON.as_bytes())).await;
        let client = client_to(&server);
        let too_long = "k".repeat(MAX_KEY_BYTES + 1);
        for bad in [
            "",
            "   ",
            "\t\r\n",
            "SYNTHETIC\r\nX-Bad: marker",
            "SYNTHETIC KEY",
            too_long.as_str(),
        ] {
            let result = client.fetch(VerifiedKey::new(bad)).await;
            assert_eq!(
                result,
                Err(UsageError::InvalidKey),
                "key length {}",
                bad.len()
            );
            assert!(
                rx.try_recv().is_err(),
                "request must not reach the transport for key length {}",
                bad.len()
            );
        }
    }

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[tokio::test]
    async fn synthetic_markers_do_not_leak_through_diagnostics() {
        let key_marker = "SYNTHETIC-KEY-MARKER-7f57";
        let body_marker = "SYNTHETIC-BODY-MARKER-7f57";
        let header_marker = "SYNTHETIC-HEADER-MARKER-7f57";
        let reply = http_reply(
            "500 Internal Server Error",
            &[("x-synthetic-marker", header_marker)],
            body_marker.as_bytes(),
        );
        let (server, request_rx) = reply_once(reply).await;
        let client = client_to(&server);
        let output = Capture(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(output.clone())
            .finish();
        let result = {
            let _guard = tracing::subscriber::set_default(subscriber);
            client.fetch(VerifiedKey::new(key_marker)).await
        };
        let error = result.expect_err("server 500 must not be success");
        assert_eq!(
            error,
            UsageError::ServerError {
                status: 500,
                retry_after: None,
            }
        );
        let head = request_rx.await.expect("server saw request");
        let head = String::from_utf8_lossy(&head);
        assert!(
            head.contains(key_marker),
            "control: synthetic key reached the request header"
        );
        let rendered = format!("{error} {error:?}");
        let log = String::from_utf8_lossy(&output.0.lock().unwrap()).into_owned();
        for (name, marker) in [
            ("key", key_marker),
            ("body", body_marker),
            ("header", header_marker),
        ] {
            assert!(
                !rendered.contains(marker),
                "rendered error leaked synthetic {name}"
            );
            assert!(
                !log.contains(marker),
                "captured log leaked synthetic {name}"
            );
        }
    }
}
