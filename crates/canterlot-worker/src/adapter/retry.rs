//! Повтор запроса к модели: типизированная причина из того, что CLI уже сообщает сам.
//! Наружу идут только числа и категория из закрытого списка, текст ошибки не пересылается.

use canterlot_proto::worker::v1::RetryInfo;
use serde_json::Value;

pub(crate) fn category(raw: Option<&str>) -> &'static str {
    canterlot_proto::retry_category(raw.unwrap_or_default())
}

/// Категория по HTTP-статусу: у итогового кадра ошибки текст бывает неинформативным,
/// а `529` и `5xx` сами называют временный отказ. `None` — статус не про отказ модели.
pub(crate) fn category_for_status(status: u16) -> Option<&'static str> {
    match status {
        401 | 403 => Some("authentication_failed"),
        402 => Some("billing_error"),
        429 => Some("rate_limit"),
        529 => Some("overloaded"),
        500..=599 => Some("server_error"),
        _ => None,
    }
}

/// Категория из названной причины, иначе из статуса; `unknown` не возвращается.
pub(crate) fn category_or_status(raw: Option<&str>, status: Option<u16>) -> Option<&'static str> {
    let named = category(raw);
    if named != "unknown" {
        return Some(named);
    }
    status.and_then(category_for_status)
}

/// Категория финального отказа OpenCode: тип ошибки, иначе статус; признак пустого
/// баланса уже разобран из сообщения или тела ответа провайдера.
pub(crate) fn from_opencode_failure_evidence(
    kind: &str,
    status: Option<u16>,
    message: &str,
    credit_balance_exhausted: bool,
) -> Option<&'static str> {
    // Пустой баланс API — не лимит подписки: хаб не ставит паузу и не повторяет ход сам.
    if credit_balance_exhausted {
        return Some("billing_error");
    }
    // Известные типы упора в лимит важнее HTTP-статуса: именованная квота с 5xx
    // не должна стать `server_error`, после которого хаб продолжил бы сам.
    if crate::adapter::opencode::failure::LIMIT_KINDS.contains(&kind) {
        return Some("rate_limit");
    }
    match kind {
        // OpenCode называет `provider.rate-limit` и перегрузку сервиса провайдера. Перегрузка
        // временная: хаб продолжит ход сам, а лимит остановил бы сессию до сброса.
        "provider.rate-limit"
            if crate::adapter::opencode::failure::is_overload(status, message) =>
        {
            Some("overloaded")
        }
        "provider.rate-limit" => Some("rate_limit"),
        "provider.auth" => Some("authentication_failed"),
        "provider.invalid-request" => Some("invalid_request"),
        "provider.internal" => Some("server_error"),
        "provider.overloaded" => Some("overloaded"),
        _ => status.and_then(category_for_status),
    }
}

/// Категория финального отказа Codex: `codexErrorInfo`, иначе HTTP-статус.
pub(crate) fn from_codex_failure(kind: &str, status: Option<u16>) -> Option<&'static str> {
    match kind {
        "unauthorized" => Some("authentication_failed"),
        "usageLimitExceeded" | "rateLimitExceeded" => Some("rate_limit"),
        "serverOverloaded" => Some("overloaded"),
        "internalServerError" => Some("server_error"),
        "contextWindowExceeded" => Some("max_output_tokens"),
        "badRequest" => Some("invalid_request"),
        _ => status.and_then(category_for_status),
    }
}

fn count(value: &Value) -> u32 {
    value
        .as_u64()
        .map_or(0, |n| n.min(u64::from(u32::MAX)) as u32)
}

/// Кадр `system/api_retry` Claude Code.
pub(crate) fn from_claude(frame: &Value) -> RetryInfo {
    let status = count(&frame["error_status"]);
    let category = category_or_status(frame["error"].as_str(), u16::try_from(status).ok())
        .unwrap_or("unknown");
    RetryInfo {
        attempt: count(&frame["attempt"]),
        max_retries: count(&frame["max_retries"]),
        delay_ms: frame["retry_delay_ms"].as_u64().unwrap_or(0),
        http_status: status,
        category: category.into(),
        no_response_waited_ms: frame["no_response"]["waited_ms"].as_u64().unwrap_or(0),
    }
}

/// `session.retry.scheduled` OpenCode: `at` — время следующей попытки в мс эпохи.
pub(crate) fn from_opencode(data: &Value, now_ms: u64) -> RetryInfo {
    let status = count(&data["error"]["status"]);
    let error = &data["error"];
    let credit_balance_exhausted =
        crate::adapter::opencode::failure::is_credit_balance_exhausted_with_code(
            error["type"].as_str().unwrap_or_default(),
            error["message"].as_str().unwrap_or_default(),
            error
                .pointer("/response/body")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            error["code"].as_str(),
        );
    let category = if credit_balance_exhausted {
        "billing_error"
    } else {
        match error["type"].as_str() {
            Some("provider.rate-limit") => "rate_limit",
            Some("provider.auth") => "authentication_failed",
            Some("provider.invalid-request") => "invalid_request",
            Some("provider.internal") => "server_error",
            _ => match status {
                529 => "overloaded",
                429 => "rate_limit",
                401 | 403 => "authentication_failed",
                402 => "billing_error",
                500..=599 => "server_error",
                _ => "unknown",
            },
        }
    };
    RetryInfo {
        attempt: data["attempt"]
            .as_u64()
            .map_or(1, |n| n.min(u64::from(u32::MAX)) as u32),
        max_retries: 0,
        delay_ms: data["at"]
            .as_u64()
            .map_or(0, |at| at.saturating_sub(now_ms)),
        http_status: status,
        category: category.into(),
        no_response_waited_ms: 0,
    }
}

/// Строка для старых PWA: `retry 2/10`, без известного потолка `retry 2`.
pub(crate) fn summary(info: &RetryInfo) -> String {
    if info.max_retries > 0 {
        format!("retry {}/{}", info.attempt, info.max_retries)
    } else {
        format!("retry {}", info.attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn from_opencode_failure(
        kind: &str,
        status: Option<u16>,
        message: &str,
    ) -> Option<&'static str> {
        let credit_balance_exhausted =
            crate::adapter::opencode::failure::is_credit_balance_exhausted(kind, message, "");
        from_opencode_failure_evidence(kind, status, message, credit_balance_exhausted)
    }

    #[test]
    fn claude_frame_with_status_and_delay() {
        let info = from_claude(&json!({"type":"system","subtype":"api_retry","attempt":2,
            "max_retries":10,"retry_delay_ms":8000,"error_status":529,"error":"overloaded"}));
        assert_eq!(
            info,
            RetryInfo {
                attempt: 2,
                max_retries: 10,
                delay_ms: 8000,
                http_status: 529,
                category: "overloaded".into(),
                no_response_waited_ms: 0,
            }
        );
        assert_eq!(summary(&info), "retry 2/10");
    }

    #[test]
    fn claude_frame_without_http_response_has_status_zero() {
        let info = from_claude(&json!({"attempt":1,"max_retries":5,"retry_delay_ms":500,
            "error_status":null,"error":"server_error"}));
        assert_eq!(info.http_status, 0);
        assert_eq!(info.category, "server_error");
    }

    #[test]
    fn claude_unknown_or_hostile_category_becomes_unknown() {
        for raw in [
            json!("brand_new_kind"),
            json!("Rate limit: key sk-secret"),
            json!(7),
            Value::Null,
        ] {
            let info = from_claude(&json!({"attempt":1,"max_retries":5,"error":raw}));
            assert_eq!(info.category, "unknown", "{raw}");
        }
    }

    #[test]
    fn claude_no_response_carries_the_wait() {
        let info = from_claude(&json!({"attempt":2,"max_retries":10,"retry_delay_ms":4000,
            "error_status":null,"error":"unknown",
            "no_response":{"waited_ms":185000,"retry_wait_ms":4000}}));
        assert_eq!(info.no_response_waited_ms, 185_000);
    }

    #[test]
    fn every_documented_category_passes_through() {
        for name in canterlot_proto::RETRY_CATEGORIES {
            assert_eq!(from_claude(&json!({"error": name})).category, name);
        }
    }

    #[test]
    fn missing_fields_are_zero_and_never_panic() {
        let info = from_claude(&json!({"attempt": -1, "max_retries": "x", "retry_delay_ms": 1.5}));
        assert_eq!((info.attempt, info.max_retries, info.delay_ms), (0, 0, 0));
    }

    #[test]
    fn opencode_event_gives_attempt_and_delay_until_the_next_try() {
        let info = from_opencode(
            &json!({"attempt":3,"at":1_700_000_008_000u64,
                "error":{"type":"provider.rate-limit","message":"slow down","status":429}}),
            1_700_000_000_000,
        );
        assert_eq!(
            (info.attempt, info.delay_ms, info.http_status),
            (3, 8000, 429)
        );
        assert_eq!(info.category, "rate_limit");
        assert_eq!(summary(&info), "retry 3");
    }

    #[test]
    fn opencode_past_time_gives_zero_delay_and_status_picks_the_category() {
        let info = from_opencode(
            &json!({"attempt":1,"at":1,"error":{"type":"x","status":529}}),
            1_000,
        );
        assert_eq!((info.delay_ms, info.category.as_str()), (0, "overloaded"));
        assert_eq!(from_opencode(&json!({}), 0).category, "unknown");
    }

    #[test]
    fn status_alone_names_a_transient_category() {
        assert_eq!(category_for_status(529), Some("overloaded"));
        assert_eq!(category_for_status(500), Some("server_error"));
        assert_eq!(category_for_status(503), Some("server_error"));
        assert_eq!(category_for_status(429), Some("rate_limit"));
        assert_eq!(category_for_status(401), Some("authentication_failed"));
        assert_eq!(category_for_status(402), Some("billing_error"));
        assert_eq!(category_for_status(404), None);
    }

    #[test]
    fn a_named_category_wins_over_the_status() {
        assert_eq!(
            category_or_status(Some("invalid_request"), Some(529)),
            Some("invalid_request")
        );
        assert_eq!(
            category_or_status(Some("unknown"), Some(529)),
            Some("overloaded")
        );
        assert_eq!(category_or_status(None, None), None);
    }

    #[test]
    fn claude_retry_with_unknown_text_and_529_status_is_overloaded() {
        let info = from_claude(&json!({"attempt":1,"max_retries":1,
            "error_status":529,"error":"unknown"}));
        assert_eq!(info.category, "overloaded");
    }

    #[test]
    fn opencode_and_codex_failures_map_to_documented_categories() {
        assert_eq!(
            from_opencode_failure("provider.internal", Some(500), ""),
            Some("server_error")
        );
        assert_eq!(
            from_opencode_failure("provider.quota", Some(429), ""),
            Some("rate_limit")
        );
        assert_eq!(
            from_opencode_failure("provider.auth", Some(401), ""),
            Some("authentication_failed")
        );
        assert_eq!(
            from_opencode_failure("weird", Some(529), ""),
            Some("overloaded")
        );
        assert_eq!(from_opencode_failure("weird", Some(200), ""), None);
        for limit in [
            "provider.quota",
            "provider.free-limit",
            "provider.go-limit",
            "provider.chatgpt-limit",
            "provider.budget-limit",
        ] {
            assert_eq!(
                from_opencode_failure(limit, Some(529), ""),
                Some("rate_limit"),
                "{limit}"
            );
        }
    }

    // Тексты из ленты: OpenCode назвал перегрузку сервиса `provider.rate-limit`.
    #[test]
    fn opencode_overload_named_rate_limit_is_overloaded() {
        for message in [
            "server_error: The inference service is overloaded. Please try again later.",
            "The inference service is overloaded. Please try again later.",
        ] {
            assert_eq!(
                from_opencode_failure("provider.rate-limit", None, message),
                Some("overloaded"),
                "{message}"
            );
        }
        assert_eq!(
            from_opencode_failure("provider.rate-limit", Some(529), ""),
            Some("overloaded")
        );
        assert_eq!(
            from_opencode_failure("provider.rate-limit", Some(503), "upstream unavailable"),
            Some("overloaded")
        );
    }

    #[test]
    fn opencode_depleted_balance_is_billing_error_not_rate_limit_or_retry() {
        let message = "credit_balance_exhausted: You have no credits remaining. Add credits at https://platform.openai.com/settings/organization/billing/ or choose another model.";
        for status in [None, Some(429)] {
            assert_eq!(
                from_opencode_failure("provider.quota", status, message),
                Some("billing_error"),
                "{status:?}"
            );
            let info = from_opencode(
                &json!({"attempt":2,"at":1_700_000_008_000u64,
                    "error":{"type":"provider.quota","message":message,"status":status}}),
                1_700_000_000_000,
            );
            assert_eq!(info.category, "billing_error", "{status:?}");
            assert_eq!(info.http_status, status.map_or(0, u32::from), "{status:?}");
            assert_eq!(info.attempt, 2);
        }
        let structured = from_opencode(
            &json!({"attempt":1,"at":1,"error":{"type":"provider.quota",
                "message":"Upstream request failed","status":429,
                "response":{"body":"{\"error\":{\"code\":\"credit_balance_exhausted\"}}"}}}),
            0,
        );
        assert_eq!(structured.category, "billing_error");
    }

    #[test]
    fn opencode_bare_quota_words_and_quotes_stay_rate_limits() {
        for message in [
            "429",
            "quota",
            "credit",
            "You have no credits remaining.",
            "Advice: \"credit_balance_exhausted: You have no credits remaining.\"",
            "credit_balance_exhausted: You have no credits remaining",
        ] {
            assert_eq!(
                from_opencode_failure("provider.quota", Some(429), message),
                Some("rate_limit"),
                "{message}"
            );
            let info = from_opencode(
                &json!({"attempt":1,"at":1,"error":{"type":"provider.quota",
                    "message":message,"status":429}}),
                0,
            );
            assert_eq!(info.category, "rate_limit", "{message}");
        }
        assert_eq!(
            from_opencode_failure(
                "provider.rate-limit",
                Some(429),
                "credit_balance_exhausted: You have no credits remaining.",
            ),
            Some("rate_limit")
        );
        assert_eq!(
            from_opencode_failure("provider.quota", Some(402), "insufficient quota"),
            Some("rate_limit")
        );
        assert_eq!(
            from_opencode_failure("provider.go-limit", Some(429), "Go usage limit reached"),
            Some("rate_limit")
        );
    }

    #[test]
    fn opencode_real_rate_limit_stays_rate_limit() {
        for (status, message) in [
            (None, ""),
            (Some(429), "slow down"),
            (Some(429), "Usage limit exceeded, resets in 2h"),
            (
                None,
                "Quota exceeded. The service is overloaded with your requests",
            ),
            (Some(503), "Rate limit exceeded, try again after 14:00"),
        ] {
            assert_eq!(
                from_opencode_failure("provider.rate-limit", status, message),
                Some("rate_limit"),
                "{message}"
            );
        }
        for limit in [
            "provider.go-limit",
            "provider.quota",
            "provider.budget-limit",
        ] {
            assert_eq!(
                from_opencode_failure(limit, None, "The inference service is overloaded."),
                Some("rate_limit"),
                "{limit}"
            );
        }
        assert_eq!(
            from_codex_failure("serverOverloaded", None),
            Some("overloaded")
        );
        assert_eq!(
            from_codex_failure("internalServerError", None),
            Some("server_error")
        );
        assert_eq!(
            from_codex_failure("unauthorized", None),
            Some("authentication_failed")
        );
        assert_eq!(from_codex_failure("other", Some(503)), Some("server_error"));
    }
}
