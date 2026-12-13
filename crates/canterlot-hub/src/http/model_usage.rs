//! Расход моделей владельца за период: владелец — только из веб-сессии,
//! произвольный владелец параметром не принимается.

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::request::Parts,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use utoipa::IntoParams;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode},
};
use crate::model_usage::{ModelUsageReport, read};

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(usage))
}

/// Параметры периода из контракта; разбором и строгостью занимается `parse_range`:
/// обычный `Query` неизвестные и повторные параметры молча пропускал бы.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ModelUsageParams {
    /// Начало диапазона включительно, RFC 3339, граница минуты в UTC; только вместе с `to`.
    pub from: Option<String>,
    /// Конец диапазона исключительно, RFC 3339, граница минуты в UTC; только вместе с `from`.
    pub to: Option<String>,
}

#[utoipa::path(get,path="/api/v1/model-usage",tag="limits",params(ModelUsageParams),responses((status=200,description="Расход токенов владельца по моделям за период; без параметров — за всё время",body=ModelUsageReport)))]
async fn usage(
    State(s): State<AppState>,
    o: Owner,
    range: Range,
) -> Result<Json<ModelUsageReport>, ApiError> {
    Ok(Json(read(&s.pool, o.owner_id, range.0).await?))
}

/// Границы диапазона `[from, to)` в UTC.
type MinuteRange = (DateTime<Utc>, DateTime<Utc>);

/// Разобранный диапазон из сырого запроса.
struct Range(Option<MinuteRange>);

impl<S> FromRequestParts<S> for Range
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, ApiError> {
        Ok(Range(parse_range(parts.uri.query())?))
    }
}

fn invalid() -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest)
}

/// Строгий разбор запроса: допустимы только пара `from`/`to` по одному разу,
/// значения — RFC 3339 с секундами и зоной, обе границы точно на минуте в UTC
/// (дробная часть может быть только нулевой), `from < to`, не больше 32 дней.
fn parse_range(query: Option<&str>) -> Result<Option<MinuteRange>, ApiError> {
    let Some(query) = query.filter(|query| !query.is_empty()) else {
        return Ok(None);
    };
    let (mut from, mut to) = (None, None);
    for piece in query.split('&') {
        let (name, value) = piece.split_once('=').ok_or_else(invalid)?;
        let name = decode(name)?;
        let value = decode(value)?;
        let slot = match name.as_str() {
            "from" => &mut from,
            "to" => &mut to,
            _ => return Err(invalid()),
        };
        if slot.is_some() || value.is_empty() {
            return Err(invalid());
        }
        *slot = Some(parse_boundary(&value)?);
    }
    match (from, to) {
        (None, None) => Ok(None),
        (Some(from), Some(to)) if from < to && to - from <= TimeDelta::days(32) => {
            Ok(Some((from, to)))
        }
        _ => Err(invalid()),
    }
}

/// Формальное значение параметра: `+` — пробел формы, `%XX` обязан быть полным
/// байтом, итог обязан быть UTF-8.
fn decode(value: &str) -> Result<String, ApiError> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let hex = bytes.get(i + 1..i + 3).ok_or_else(invalid)?;
                let hex = std::str::from_utf8(hex).map_err(|_| invalid())?;
                let byte = u8::from_str_radix(hex, 16).map_err(|_| invalid())?;
                out.push(byte);
                i += 3;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| invalid())
}

/// RFC 3339 дословно: `YYYY-MM-DDThh:mm:ss[.дробь](Z|±hh:mm)`. Chrono поверх этой
/// формы решает только календарь и зону; пробел вместо `T` и дата без времени
/// сюда не проходят.
fn parse_boundary(value: &str) -> Result<DateTime<Utc>, ApiError> {
    let bytes = value.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> bool {
        bytes
            .get(range)
            .is_some_and(|part| part.iter().all(|b| b.is_ascii_digit()))
    };
    let shape = bytes.len() >= 20
        && digits(0..4)
        && bytes.get(4) == Some(&b'-')
        && digits(5..7)
        && bytes.get(7) == Some(&b'-')
        && digits(8..10)
        && matches!(bytes.get(10), Some(b'T' | b't'))
        && digits(11..13)
        && bytes.get(13) == Some(&b':')
        && digits(14..16)
        && bytes.get(16) == Some(&b':')
        && digits(17..19);
    if !shape {
        return Err(invalid());
    }
    let mut i = 19;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
            i += 1;
        }
        // Chrono читает не больше девяти знаков дроби и остальные отбрасывает:
        // ненулевая цифра за девятым знаком обязана отклоняться здесь, по исходной записи.
        if i == start || bytes[start..i].iter().any(|b| *b != b'0') {
            return Err(invalid());
        }
    }
    let zone_ok = match bytes.get(i) {
        Some(b'Z' | b'z') => i + 1 == bytes.len(),
        Some(b'+' | b'-') => {
            i + 6 == bytes.len()
                && digits(i + 1..i + 3)
                && bytes.get(i + 3) == Some(&b':')
                && digits(i + 4..i + 6)
        }
        _ => false,
    };
    if !zone_ok {
        return Err(invalid());
    }
    let parsed = DateTime::parse_from_rfc3339(value).map_err(|_| invalid())?;
    let utc = parsed.with_timezone(&Utc);
    // Минутная граница считается в UTC: секунды и дробная часть обязаны быть нулями.
    if utc.timestamp() % 60 != 0 || utc.timestamp_subsec_nanos() != 0 {
        return Err(invalid());
    }
    Ok(utc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(query: &str) -> Result<Option<MinuteRange>, ApiError> {
        parse_range(Some(query))
    }

    #[test]
    fn absent_or_empty_query_is_all_time() {
        assert_eq!(parse_range(None).unwrap(), None);
        assert_eq!(range("").unwrap(), None);
    }

    #[test]
    fn pair_of_minute_boundaries_is_accepted_in_any_order() {
        let want = (
            "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
            "2026-01-02T00:00:00Z".parse::<DateTime<Utc>>().unwrap(),
        );
        // Запрос из клиента: разделители и двоеточия закодированы.
        assert_eq!(
            range("from=2026-01-01T00%3A00%3A00Z&to=2026-01-02T00%3A00%3A00Z").unwrap(),
            Some(want)
        );
        assert_eq!(
            range("to=2026-01-02T00:00:00Z&from=2026-01-01T00:00:00Z").unwrap(),
            Some(want)
        );
        // Нулевая дробь и минуты в другом поясе, дающие ту же границу UTC, допустимы.
        assert!(range("from=2026-01-01T00:00:00.000Z&to=2026-01-02T03:00:00%2B03:00").is_ok());
        // Длинная полностью нулевая дробь — та же граница минуты.
        assert!(
            range("from=2026-01-01T00:00:00.0000000000Z&to=2026-01-02T00:00:00.000000000000Z")
                .is_ok()
        );
        // Ровно 32 дня — предел включительно.
        assert!(range("from=2026-01-01T00:00:00Z&to=2026-02-02T00:00:00Z").is_ok());
    }

    #[test]
    fn unknown_duplicate_and_half_pairs_are_rejected() {
        for query in [
            "owner_id=00000000-0000-0000-0000-000000000000",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&owner_id=x",
            "from=2026-01-01T00:00:00Z&from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
            "to=2026-01-02T00:00:00Z&to=2026-01-02T00:00:00Z&from=2026-01-01T00:00:00Z",
            "from=2026-01-01T00:00:00Z",
            "to=2026-01-02T00:00:00Z",
            "from=&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=",
            "from",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&",
            "&from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&&to=2026-01-02T00:00:00Z",
            "FROM=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z&cost=1",
            // Закодированное имя не прячет чужой параметр: decode видит его целиком.
            "owner%5Fid=x&from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00Z%",
            "from=2026-01-01T00:00:00Z&to=%zz",
        ] {
            let error = range(query).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{query}");
        }
    }

    #[test]
    fn boundaries_must_be_rfc3339_minute_aligned_half_open_ranges() {
        for query in [
            // Неполные и не RFC 3339 формы.
            "from=2026-01-01&to=2026-01-02T00:00:00Z",
            "from=2026-01-01 00:00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00+0300&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00.Z&to=2026-01-02T00:00:00Z",
            "from=2026-13-01T00:00:00Z&to=2026-01-02T00:00:00Z",
            "from=2026-02-30T00:00:00Z&to=2026-03-02T00:00:00Z",
            // Секунды и ненулевая дробь границу минуты ломают.
            "from=2026-01-01T00:00:30Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00.500Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00.000000001Z",
            // Ненулевая цифра за пределами точности chrono не должна молча отбрасываться.
            "from=2026-01-01T00:00:00.0000000001Z&to=2026-01-02T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=2026-01-02T00:00:00.0000000001Z",
            "from=2026-01-01T00:00:00.000000000000000001Z&to=2026-01-02T00:00:00Z",
            // Половина открытого интервала и диапазон длиннее 32 дней.
            "from=2026-01-01T00:00:00Z&to=2026-01-01T00:00:00Z",
            "from=2026-01-02T00:00:00Z&to=2026-01-01T00:00:00Z",
            "from=2026-01-01T00:00:00Z&to=2026-02-02T00:01:00Z",
        ] {
            let error = range(query).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{query}");
        }
    }
}
