//! Что значит отказ хода: упор в лимит, переполнение контекста, застрявшая сессия. Здесь
//! источник лимита — только отказ провайдера; окна вне хода приходят прямым опросом Go.

use super::events::RunFailure;
use crate::adapter::{LimitFact, LimitWindow};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 2.1.4 сводил отказы подписок к `provider.quota`; с 2.2.5 у Go, ChatGPT и бюджета рабочего
/// пространства свои типы. `provider.model-budget-limit` (потолок трат одной модели) сюда не
/// входит: другая модель того же харнесса работает, это ошибка хода, а не упор в лимит.
pub(crate) const LIMIT_KINDS: [&str; 5] = [
    "provider.quota",
    "provider.free-limit",
    "provider.go-limit",
    "provider.chatgpt-limit",
    "provider.budget-limit",
];
const FREE_LIMIT: &str = "provider.free-limit";
const INVALID_REQUEST: &str = "provider.invalid-request";
pub const AUTH_FAILURE: &str = "provider.auth";
/// Модели провайдера пропали из-под живой сессии: обычно это потерянный вход.
pub const NO_ROUTE: &str = "provider.no-route";
/// 2.4.6 отличает отказ подписки OpenCode Go (приостановлена, истекла, закончилась) от отказа
/// входа: это не про учётные данные, а про оплату, и вход заново не поможет.
pub const GO_ACCESS: &str = "provider.go-access";
const FIVE_HOURS_MS: u64 = 5 * 60 * 60 * 1000;

/// Регион аккаунта, в котором провайдер не даёт модель. OpenCode сводит такой отказ (403) к
/// `provider.auth`, но вход тут в порядке: смена ключа не поможет, нужна другая модель или
/// другой регион в настройках аккаунта.
const REGION_TEXTS: [&str; 6] = [
    "regionerror",
    "not available in your country",
    "not available in your region",
    "unsupported_country",
    "country, region, or territory not supported",
    "user location is not supported",
];

pub fn is_region_refusal(failure: &RunFailure) -> bool {
    if failure.kind != AUTH_FAILURE {
        return false;
    }
    let message = failure.message.to_lowercase();
    REGION_TEXTS.iter().any(|text| message.contains(text))
}

/// Шаблоны `provider-error.ts` версии 2.1.4 без регулярных выражений. Тип ошибки переполнение
/// не отличает. Пропуск не страшен: остаётся блок ошибки и проверка на застревание.
const OVERFLOW_TEXTS: [&str; 22] = [
    "prompt is too long",
    "prompt too long",
    "prompt exceeds max length",
    "input is too long for",
    "too large for the model",
    "too large for model",
    "exceeded this model context window limit",
    "exceeds the context window",
    "maximum context length",
    "number of input tokens exceeds",
    "reduce the length of the messages",
    "exceeds the available context size",
    "greater than the context length",
    "context window exceeds limit",
    "exceeded model token limit",
    "context_length_exceeded",
    "context length exceeded",
    "context length is only",
    "model_context_window_exceeded",
    "too many tokens",
    "token limit exceeded",
    "request_too_large",
];

pub fn is_overflow(kind: &str, message: &str, body: &str) -> bool {
    if kind != INVALID_REQUEST {
        return false;
    }
    let text = format!("{message}\n{body}").to_lowercase();
    OVERFLOW_TEXTS.iter().any(|pattern| text.contains(pattern))
}

const CREDIT_BALANCE_CODE: &str = "credit_balance_exhausted";
pub(crate) const CREDIT_BALANCE_TEXT: &str =
    "credit_balance_exhausted: You have no credits remaining.";

/// Каноническое начало отказа: после точки должны стоять конец или пробельный символ,
/// иначе это уже другой текст, а не тот же отказ с пояснением.
pub(crate) fn has_canonical_credit_balance_prefix(message: &str) -> bool {
    let Some(after) = message.trim_start().strip_prefix(CREDIT_BALANCE_TEXT) else {
        return false;
    };
    after.chars().next().is_none_or(char::is_whitespace)
}

/// Исчерпан баланс API, а не окно подписки: OpenCode отдаёт это как `provider.quota`, но
/// положительный признак — только каноническое начало сообщения или настоящий код ошибки
/// провайдера в разобранном теле ответа. Голые 429, слова про квоту и цитаты не подходят.
pub fn is_credit_balance_exhausted(kind: &str, message: &str, body: &str) -> bool {
    is_credit_balance_exhausted_with_code(kind, message, body, None)
}

/// То же с прямым кодом ошибки в структурированном отказе, если CLI его отдал.
pub fn is_credit_balance_exhausted_with_code(
    kind: &str,
    message: &str,
    body: &str,
    code: Option<&str>,
) -> bool {
    if kind != "provider.quota" {
        return false;
    }
    if code == Some(CREDIT_BALANCE_CODE) {
        return true;
    }
    if has_canonical_credit_balance_prefix(message) {
        return true;
    }
    structured_credit_balance_code(body)
}

fn structured_credit_balance_code(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body.trim()) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(error) = object.get("error").and_then(Value::as_object) {
        return error.get("code").and_then(Value::as_str) == Some(CREDIT_BALANCE_CODE);
    }
    object.get("code").and_then(Value::as_str) == Some(CREDIT_BALANCE_CODE)
}

const WEEKLY_GO_LIMIT_PREFIX: &str = "OpenCode Go weekly usage limit reached.";
const MONTHLY_GO_LIMIT_PREFIX: &str = "OpenCode Go monthly usage limit reached.";

/// Канонический отказ Go с названным окном. После точки допустимы только конец сообщения или
/// пробельный символ: цитаты, чужие префиксы и похожий текст окно не выбирают.
fn canonical_go_window(failure: &RunFailure) -> Option<LimitWindow> {
    if failure.kind != "provider.go-limit" {
        return None;
    }
    let message = failure.message.trim_start();
    for (prefix, window) in [
        (WEEKLY_GO_LIMIT_PREFIX, LimitWindow::Weekly),
        (MONTHLY_GO_LIMIT_PREFIX, LimitWindow::Monthly),
    ] {
        let Some(after) = message.strip_prefix(prefix) else {
            continue;
        };
        if after.chars().next().is_none_or(char::is_whitespace) {
            return Some(window);
        }
    }
    None
}

/// Упор в лимит. Канонический отказ Go может назвать недельное или месячное окно: оно
/// сильнее подсказки повтора, а срок сброса из неё не берётся. У безымянного отказа окна
/// нет: по-прежнему ожидание дольше пяти часов считается недельным окном.
pub fn limit_fact(failure: &RunFailure, model: &str, now_ms: u64) -> Option<LimitFact> {
    if failure.credit_balance_exhausted || !LIMIT_KINDS.contains(&failure.kind.as_str()) {
        return None;
    }
    let (window, named) = match canonical_go_window(failure) {
        Some(window) => (window, true),
        None => {
            let window = match failure.retry_after_ms {
                Some(wait) if wait > FIVE_HOURS_MS => LimitWindow::Weekly,
                _ => LimitWindow::FiveHour,
            };
            (window, false)
        }
    };
    let resets_at_ms = if named {
        None
    } else {
        failure
            .retry_after_ms
            .and_then(|wait| now_ms.checked_add(wait))
    };
    // Бесплатный лимит не относится к подписке: подписка Go при этом жива, и платные модели
    // харнесса работают. Окно и сброс остаются заполненными для старого хаба.
    if failure.kind == FREE_LIMIT && !model.is_empty() {
        return Some(LimitFact::ModelReached {
            model: model.to_owned(),
            window,
            resets_at_ms,
        });
    }
    Some(LimitFact::Reached {
        window,
        resets_at_ms,
    })
}

/// Слова про квоту, лимит использования или время сброса: с ними отказ остаётся упором в лимит,
/// даже если рядом упомянута перегрузка.
const QUOTA_WORDS: [&str; 9] = [
    "usage limit",
    "quota",
    "exceed",
    "reset",
    "billing",
    "credit",
    "insufficient",
    "subscription",
    "try again after",
];

/// OpenCode называет `provider.rate-limit` и перегрузку сервиса провайдера (`server_error:
/// The inference service is overloaded`). Перегрузка временная и сброса у неё нет, поэтому она
/// не лимит: сессию не ставят на паузу, хаб продолжает ход сам. Признак перегрузки: текст
/// про перегрузку, `server_error`, статус `529` или `5xx`; слова про квоту его отменяют.
pub(crate) fn is_overload(status: Option<u16>, message: &str) -> bool {
    let text = message.to_lowercase();
    if QUOTA_WORDS.iter().any(|word| text.contains(word)) {
        return false;
    }
    text.contains("overloaded")
        || text.contains("server_error")
        || status.is_some_and(|status| (500..=599).contains(&status))
}

/// Отказ общей базы SQLite: писатель ждал `busy_timeout` и не дождался. OpenCode отдаёт его
/// как `Session.StructuredError` без типа, только с текстом `effect/sql/SqlError`. Это
/// временный отказ: тот же ход проходит после паузы, история и ввод уже записаны.
pub fn is_transient_db_lock(failure: &RunFailure) -> bool {
    if failure.kind != "unknown" && !failure.kind.is_empty() {
        return false;
    }
    let message = failure.message.trim().to_lowercase();
    message == "failed to execute statement"
        || message.contains("locktimeouterror")
        || message.contains("database is locked")
}

/// Один и тот же отказ подряд: история не меняется, следующий ввод получит то же самое.
/// Причина отказа у провайдера не установлена, поэтому здесь сверяется только текст, и
/// хранится только его сумма.
#[derive(Default)]
pub struct StuckWatch {
    last: Option<[u8; 32]>,
}

impl StuckWatch {
    /// `true`, если этот отказ повторяет предыдущий.
    pub fn on_failure(&mut self, failure: &RunFailure) -> bool {
        if failure.kind != INVALID_REQUEST {
            self.last = None;
            return false;
        }
        let digest: [u8; 32] = Sha256::digest(failure.message.as_bytes()).into();
        self.last.replace(digest) == Some(digest)
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn failure(kind: &str, message: &str, wait: Option<u64>) -> RunFailure {
        RunFailure {
            kind: kind.into(),
            message: message.into(),
            status: None,
            retry_after_ms: wait,
            overflow: false,
            credit_balance_exhausted: is_credit_balance_exhausted(kind, message, ""),
        }
    }

    const MODEL: &str = "opencode/deepseek-v4.1-flash-free";
    const CREDIT_BALANCE: &str = "credit_balance_exhausted: You have no credits remaining. Add credits at https://platform.openai.com/settings/organization/billing/ or choose another model.";

    // Бесплатный лимит не относится к подписке: Go жива, и пауза на весь провайдер была бы ложной.
    #[test]
    fn a_free_limit_names_the_model() {
        let fact = limit_fact(
            &failure("provider.free-limit", "x", Some(80_814_000)),
            MODEL,
            1_000,
        );
        assert_eq!(
            fact,
            Some(LimitFact::ModelReached {
                model: MODEL.into(),
                window: LimitWindow::Weekly,
                resets_at_ms: Some(80_815_000),
            })
        );
    }

    #[test]
    fn a_free_limit_without_a_known_model_stays_a_provider_limit() {
        let fact = limit_fact(&failure("provider.free-limit", "x", None), "", 5);
        assert_eq!(
            fact,
            Some(LimitFact::Reached {
                window: LimitWindow::FiveHour,
                resets_at_ms: None,
            })
        );
    }

    #[test]
    fn long_wait_goes_to_the_long_window() {
        let fact = limit_fact(
            &failure("provider.quota", "x", Some(80_814_000)),
            MODEL,
            1_000,
        );
        assert_eq!(
            fact,
            Some(LimitFact::Reached {
                window: LimitWindow::Weekly,
                resets_at_ms: Some(80_815_000),
            })
        );
    }

    #[test]
    fn short_wait_and_no_wait_go_to_the_short_window() {
        let fact = limit_fact(&failure("provider.quota", "x", Some(3_600_000)), MODEL, 5);
        assert_eq!(
            fact,
            Some(LimitFact::Reached {
                window: LimitWindow::FiveHour,
                resets_at_ms: Some(3_600_005),
            })
        );
        let fact = limit_fact(&failure("provider.quota", "x", None), MODEL, 5);
        assert_eq!(
            fact,
            Some(LimitFact::Reached {
                window: LimitWindow::FiveHour,
                resets_at_ms: None,
            })
        );
    }

    // Типы отказов подписок 2.2.5 и 2.2.6 рядом с прежним `provider.quota` версии 2.1.4.
    #[test]
    fn subscription_limits_of_both_versions_are_reached_limits() {
        for kind in [
            "provider.quota",
            "provider.go-limit",
            "provider.chatgpt-limit",
            "provider.budget-limit",
        ] {
            assert_eq!(
                limit_fact(&failure(kind, "x", Some(3_600_000)), MODEL, 5),
                Some(LimitFact::Reached {
                    window: LimitWindow::FiveHour,
                    resets_at_ms: Some(3_600_005),
                }),
                "{kind}"
            );
        }
    }

    const WEEKLY_GO_LIMIT: &str = "OpenCode Go weekly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.";
    const MONTHLY_GO_LIMIT: &str = "OpenCode Go monthly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.";

    // Названное окно Go сильнее ожидания: короткая и длинная подсказка повтора сроком сброса не являются.
    #[test]
    fn canonical_named_go_limit_keeps_its_window_without_inventing_a_reset() {
        const PAID_GO_MODEL: &str = "opencode-go/deepseek-v4.1-flash";
        let cases = [
            (
                "OpenCode Go weekly usage limit reached.",
                LimitWindow::Weekly,
            ),
            (WEEKLY_GO_LIMIT, LimitWindow::Weekly),
            (
                "OpenCode Go monthly usage limit reached.",
                LimitWindow::Monthly,
            ),
            (MONTHLY_GO_LIMIT, LimitWindow::Monthly),
        ];
        for (message, window) in cases {
            for wait in [None, Some(3_600_000), Some(80_814_000)] {
                let fact = limit_fact(
                    &failure("provider.go-limit", message, wait),
                    PAID_GO_MODEL,
                    1_000,
                );
                assert_eq!(
                    fact,
                    Some(LimitFact::Reached {
                        window,
                        resets_at_ms: None,
                    }),
                    "{message}: {wait:?}"
                );
            }
        }
    }

    // Цитата, неякорное упоминание, синтетические 5ч/rolling и Extra Usage окно не выбирают.
    #[test]
    fn named_go_window_is_not_guessed_from_prose_or_synthetic_forms() {
        for message in [
            "Advice: \"OpenCode Go weekly usage limit reached.\"",
            "Notice: OpenCode Go weekly usage limit reached.",
            "OpenCode Go weekly usage limit reached.evil",
            "OpenCode Go 5-hour usage limit reached.",
            "OpenCode Go rolling usage limit reached.",
            "Turn on Extra Usage on the Go page in OpenCode Console to keep going.",
        ] {
            for (wait, window, reset) in [
                (3_600_000, LimitWindow::FiveHour, 3_601_000),
                (80_814_000, LimitWindow::Weekly, 80_815_000),
            ] {
                let fact = limit_fact(
                    &failure("provider.go-limit", message, Some(wait)),
                    MODEL,
                    1_000,
                );
                assert_eq!(
                    fact,
                    Some(LimitFact::Reached {
                        window,
                        resets_at_ms: Some(reset),
                    }),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn named_go_words_do_not_override_other_failure_kinds() {
        for kind in [
            "provider.go-access",
            "provider.auth",
            "provider.rate-limit",
            "provider.invalid-request",
            "provider.model-budget-limit",
        ] {
            assert_eq!(
                limit_fact(
                    &failure(kind, WEEKLY_GO_LIMIT, Some(3_600_000)),
                    MODEL,
                    1_000
                ),
                None,
                "{kind}"
            );
        }
        for message in [
            "prompt is too long",
            "OpenCode Go monthly usage limit reached.",
        ] {
            assert_eq!(
                limit_fact(
                    &failure("provider.invalid-request", message, Some(3_600_000)),
                    MODEL,
                    1_000,
                ),
                None,
                "{message}"
            );
        }
        for kind in ["provider.go-access", "provider.rate-limit"] {
            assert_eq!(
                limit_fact(
                    &failure(
                        kind,
                        "Turn on Extra Usage on the Go page in OpenCode Console to keep going.",
                        Some(3_600_000),
                    ),
                    MODEL,
                    1_000,
                ),
                None,
                "{kind}"
            );
        }
        let billing = failure("provider.quota", CREDIT_BALANCE, Some(3_600_000));
        assert_eq!(limit_fact(&billing, MODEL, 1_000), None);
    }

    #[test]
    fn legacy_generic_and_free_limits_keep_their_existing_behavior() {
        for kind in ["provider.chatgpt-limit", "provider.budget-limit"] {
            for (wait, window, reset) in [
                (3_600_000, LimitWindow::FiveHour, 3_601_000),
                (80_814_000, LimitWindow::Weekly, 80_815_000),
            ] {
                let fact = limit_fact(&failure(kind, WEEKLY_GO_LIMIT, Some(wait)), MODEL, 1_000);
                assert_eq!(
                    fact,
                    Some(LimitFact::Reached {
                        window,
                        resets_at_ms: Some(reset),
                    }),
                    "{kind}"
                );
            }
        }
        for kind in ["provider.quota", "provider.go-limit"] {
            for (wait, window, reset) in [
                (3_600_000, LimitWindow::FiveHour, 3_601_000),
                (80_814_000, LimitWindow::Weekly, 80_815_000),
            ] {
                let fact = limit_fact(
                    &failure(kind, "Go usage limit reached", Some(wait)),
                    MODEL,
                    1_000,
                );
                assert_eq!(
                    fact,
                    Some(LimitFact::Reached {
                        window,
                        resets_at_ms: Some(reset),
                    }),
                    "{kind}"
                );
            }
        }
        let free = "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.";
        let cases: [(Option<u64>, LimitWindow, Option<u64>); 3] = [
            (None, LimitWindow::FiveHour, None),
            (Some(3_600_000), LimitWindow::FiveHour, Some(3_601_000)),
            (Some(80_814_000), LimitWindow::Weekly, Some(80_815_000)),
        ];
        for (wait, window, reset) in cases {
            let fact = limit_fact(&failure("provider.free-limit", free, wait), MODEL, 1_000);
            assert_eq!(
                fact,
                Some(LimitFact::ModelReached {
                    model: MODEL.into(),
                    window,
                    resets_at_ms: reset,
                })
            );
        }
    }

    #[test]
    fn other_failures_and_a_huge_wait_are_harmless() {
        for kind in ["provider.rate-limit", "provider.model-budget-limit"] {
            assert_eq!(
                limit_fact(&failure(kind, "x", Some(1)), MODEL, 5),
                None,
                "{kind}"
            );
        }
        let fact = limit_fact(&failure("provider.quota", "x", Some(u64::MAX)), MODEL, 5);
        assert_eq!(
            fact,
            Some(LimitFact::Reached {
                window: LimitWindow::Weekly,
                resets_at_ms: None,
            })
        );
    }

    // Лента показывала перегрузку как `provider.rate-limit`: лимитом она не становится ни по
    // типу, ни по тексту.
    #[test]
    fn an_overload_is_not_a_limit_fact() {
        for message in [
            "server_error: The inference service is overloaded. Please try again later.",
            "The inference service is overloaded. Please try again later.",
        ] {
            let overload = failure("provider.rate-limit", message, None);
            assert_eq!(limit_fact(&overload, MODEL, 5), None, "{message}");
            assert_eq!(overload.category(), Some("overloaded"), "{message}");
        }
    }

    #[test]
    fn overload_needs_the_text_or_a_server_status() {
        assert!(is_overload(None, "The inference service is overloaded"));
        assert!(is_overload(None, "server_error: try later"));
        assert!(is_overload(Some(529), ""));
        assert!(is_overload(Some(500), "boom"));
        assert!(!is_overload(None, ""));
        assert!(!is_overload(Some(429), "slow down"));
        assert!(!is_overload(
            Some(503),
            "Usage limit reached, resets at 14:00"
        ));
        assert!(!is_overload(None, "Quota exceeded: service is overloaded"));
    }

    #[test]
    fn same_invalid_request_twice_is_stuck() {
        let mut watch = StuckWatch::default();
        let one = failure(INVALID_REQUEST, "same", None);
        assert!(!watch.on_failure(&one));
        assert!(watch.on_failure(&one));
        assert!(watch.on_failure(&one), "every later repeat too");
    }

    #[test]
    fn other_text_or_other_kind_breaks_the_row() {
        let mut watch = StuckWatch::default();
        assert!(!watch.on_failure(&failure(INVALID_REQUEST, "one", None)));
        assert!(!watch.on_failure(&failure(INVALID_REQUEST, "two", None)));
        assert!(!watch.on_failure(&failure("provider.internal", "two", None)));
        assert!(!watch.on_failure(&failure(INVALID_REQUEST, "two", None)));
        watch.reset();
        assert!(!watch.on_failure(&failure(INVALID_REQUEST, "two", None)));
    }

    #[test]
    fn a_locked_shared_database_is_transient() {
        assert!(is_transient_db_lock(&failure(
            "unknown",
            "Failed to execute statement",
            None
        )));
        assert!(is_transient_db_lock(&failure(
            "unknown",
            "effect/sql/SqlError/LockTimeoutError: database is locked",
            None
        )));
        assert!(is_transient_db_lock(&failure(
            "",
            "database is locked",
            None
        )));
    }

    #[test]
    fn other_failures_are_not_retried_as_a_lock() {
        assert!(!is_transient_db_lock(&failure(
            "provider.internal",
            "Failed to execute statement",
            None
        )));
        assert!(!is_transient_db_lock(&failure(
            "unknown",
            "упал провайдер",
            None
        )));
        assert!(!is_transient_db_lock(&failure(
            "provider.invalid-request",
            "database is locked",
            None
        )));
    }

    // Отказ по региону аккаунта приходит как ошибка доступа, но вход тут ни при чём.
    #[test]
    fn a_region_refusal_is_recognised_in_the_auth_failure() {
        for text in [
            "RegionError: This model is not available in your country",
            "This model is not available in your REGION",
            "unsupported_country",
            "The country, region, or territory not supported",
            "User location is not supported for the API use",
        ] {
            assert!(
                is_region_refusal(&failure("provider.auth", text, None)),
                "{text}"
            );
        }
        assert!(!is_region_refusal(&failure(
            "provider.auth",
            "invalid api key",
            None
        )));
        assert!(!is_region_refusal(&failure(
            "provider.quota",
            "RegionError",
            None
        )));
    }

    #[test]
    fn canonical_depleted_balance_is_non_retryable_billing_without_a_limit_fact() {
        for status in [None, Some(429)] {
            let mut observed = failure("provider.quota", CREDIT_BALANCE, Some(1_800_000));
            observed.status = status;
            assert!(observed.credit_balance_exhausted, "{status:?}");
            assert_eq!(observed.category(), Some("billing_error"), "{status:?}");
            assert_eq!(limit_fact(&observed, MODEL, 5), None, "{status:?}");
        }
    }

    #[test]
    fn canonical_prefix_needs_end_or_whitespace_after_the_period() {
        for message in [
            CREDIT_BALANCE_TEXT,
            "credit_balance_exhausted: You have no credits remaining. More advice",
            "\n  credit_balance_exhausted: You have no credits remaining.\nMore advice",
        ] {
            assert!(has_canonical_credit_balance_prefix(message), "{message:?}");
        }
        for message in [
            "credit_balance_exhausted: You have no credits remaining.evil",
            "credit_balance_exhausted: You have no credits remaining",
            "advice: credit_balance_exhausted: You have no credits remaining.",
        ] {
            assert!(!has_canonical_credit_balance_prefix(message), "{message:?}");
        }
    }

    #[test]
    fn structured_provider_code_is_enough_but_only_as_a_real_code() {
        let error = |message: &str, body: &str| {
            RunFailure::from_error(Some(&json!({
                "type": "provider.quota",
                "message": message,
                "status": 429,
                "retryAfterMs": 1_800_000,
                "response": {"body": body},
            })))
        };
        let structured = error(
            "Upstream request failed",
            r#"{"error":{"message":"synthetic","code":"credit_balance_exhausted"}}"#,
        );
        assert!(structured.credit_balance_exhausted);
        assert_eq!(structured.category(), Some("billing_error"));
        assert_eq!(limit_fact(&structured, MODEL, 5), None);
        let top_level = error(
            "Upstream request failed",
            r#"{"code":"credit_balance_exhausted"}"#,
        );
        assert!(top_level.credit_balance_exhausted);
        assert_eq!(top_level.category(), Some("billing_error"));
        let direct = RunFailure::from_error(Some(&json!({
            "type": "provider.quota",
            "message": "Upstream request failed",
            "status": 429,
            "code": "credit_balance_exhausted",
        })));
        assert!(direct.credit_balance_exhausted);
        assert_eq!(direct.category(), Some("billing_error"));
        assert_eq!(limit_fact(&direct, MODEL, 5), None);

        for body in [
            r#""credit_balance_exhausted""#,
            r#"{"error":"credit_balance_exhausted"}"#,
            r#"{"error":{"message":"quoted \"code\": \"credit_balance_exhausted\""}}"#,
            r#"{"error":{"metadata":{"code":"credit_balance_exhausted"}}}"#,
            r#"{"error":{"code":"credit_balance_exhausted_example"}}"#,
            r#"{"message":"credit_balance_exhausted"}"#,
        ] {
            let negative = error("Upstream request failed", body);
            assert!(!negative.credit_balance_exhausted, "{body}");
            assert_eq!(negative.category(), Some("rate_limit"), "{body}");
            assert!(limit_fact(&negative, MODEL, 5).is_some(), "{body}");
        }
    }

    #[test]
    fn bares_words_quotes_other_kinds_and_real_limits_keep_their_meaning() {
        for (kind, message, status) in [
            ("provider.quota", "429", Some(429)),
            ("provider.quota", "quota", Some(429)),
            ("provider.quota", "credit", Some(429)),
            (
                "provider.quota",
                "You have no credits remaining.",
                Some(429),
            ),
            (
                "provider.quota",
                "Advice: \"credit_balance_exhausted: You have no credits remaining.\"",
                None,
            ),
            (
                "provider.quota",
                "credit_balance_exhausted: You have no credits remaining",
                Some(429),
            ),
            (
                "provider.quota",
                "credit_balance_exhausted: You have no credits remaining.evil",
                Some(429),
            ),
            ("provider.rate-limit", CREDIT_BALANCE, Some(429)),
            ("provider.quota", "Go usage limit reached", Some(429)),
            ("provider.quota", "insufficient quota", Some(402)),
        ] {
            let mut item = failure(kind, message, Some(1_800_000));
            item.status = status;
            assert!(!item.credit_balance_exhausted, "{kind}: {message}");
            assert_eq!(item.category(), Some("rate_limit"), "{kind}: {message}");
            if kind == "provider.quota" {
                assert!(limit_fact(&item, MODEL, 5).is_some(), "{kind}: {message}");
            }
        }
        let quoted_body = RunFailure::from_error(Some(&json!({
            "type": "provider.quota",
            "message": "Upstream request failed",
            "response": {"body": r#"{"error":{"message":"\"credit_balance_exhausted\""}}"#},
        })));
        assert!(!quoted_body.credit_balance_exhausted);
    }

    #[test]
    fn invalid_parameters_are_not_an_overflow() {
        let observed = "The request contains invalid parameters. Check the request body for any errors or inconsistencies.";
        assert!(!is_overflow(INVALID_REQUEST, observed, ""));
        assert!(is_overflow(INVALID_REQUEST, "Prompt is too long", ""));
        assert!(!is_overflow("provider.internal", "prompt is too long", ""));
    }
}
