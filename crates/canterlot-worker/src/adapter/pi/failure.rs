//! Коды запуска и выхода Pi и разбор отказов провайдера.
//! Текст ошибок Pi остаётся в диагностике; наружу идут коды и события лимита или
//! переполнения контекста, общие с остальными адаптерами.

use super::install::PiInstallError;
use super::process::PiStartError;
use crate::adapter::LimitWindow;

pub fn start_code(error: &PiInstallError) -> &'static str {
    match error {
        PiInstallError::NotFound(_) => "cli_not_found",
        PiInstallError::BadPackage(_) => "cli_package_broken",
        PiInstallError::NodeMissing(_) => "node_not_found",
        PiInstallError::BelowMinimum(_) => "cli_too_old",
    }
}

pub fn process_start_code(error: &PiStartError) -> &'static str {
    match error {
        PiStartError::Io(_) | PiStartError::NoPid | PiStartError::NotSpawned(_) => {
            "cli_launch_failed"
        }
    }
}

/// Ранний выход процесса: только узнаваемые отказы загрузчика, без текста наружу.
pub fn exit_cause(stderr: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("ERR_MODULE_NOT_FOUND")
        || text.contains("Cannot find module")
        || text.contains("canterlot launcher:")
    {
        Some("pi_launcher_failed")
    } else {
        None
    }
}

/// Что значит отказ провайдера из `errorMessage` Pi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderFailure {
    /// Упор в лимит провайдера: 429, квота подписки, исчерпанный бюджет.
    Limit,
    /// Переполнение контекстного окна: просьба сократить сообщения.
    Context,
}

/// Шаблоны `errorMessage` Pi. Записаны с заглушки OpenAI (`provider_limit.jsonl`,
/// `provider_context.jsonl`); остальные строки — те же отказы у других провайдеров,
/// которые Pi передаёт без типа и сохраняет только текстом.
const LIMIT_TEXTS: &[&str] = &[
    "rate_limit_exceeded",
    "rate limit exceeded",
    "rate limit reached",
    "rate_limit_error",
    "usage_limit_reached",
    "usage limit reached",
    "quota exceeded",
    "insufficient_quota",
    "resource_exhausted",
    "you exceeded your current quota",
    "too many requests",
    "exceeded_current_quota_error",
];

const CONTEXT_TEXTS: &[&str] = &[
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context window",
    "exceeds the context",
    "prompt is too long",
    "prompt too long",
    "input is too long",
    "too many tokens",
    "reduce the length of the messages",
    "model_context_window_exceeded",
    "request_too_large",
];

/// Классификация отказа по тексту. Сначала контекст: отказ 400 с
/// `context_length_exceeded` не должен стать лимитом из-за слова «limit».
pub fn classify(message: &str) -> Option<ProviderFailure> {
    let text = message.to_lowercase();
    if CONTEXT_TEXTS.iter().any(|pattern| text.contains(pattern)) || over_plan_context(&text) {
        return Some(ProviderFailure::Context);
    }
    if LIMIT_TEXTS.iter().any(|pattern| text.contains(pattern)) || reached_usage_limit(&text) {
        return Some(ProviderFailure::Limit);
    }
    None
}

/// Фраза Kimi: «You've reached your … usage limit». Шаблоны без регулярных выражений,
/// поэтому ищем обе части по порядку: одно слово «usage» лимитом не делает.
fn reached_usage_limit(text: &str) -> bool {
    text.find("reached your ")
        .is_some_and(|at| text[at..].contains("usage limit"))
}

/// Отказ тарифа по длине беседы (Kimi): 403 `permission_denied_error` «supports only …
/// up to 256K context». Одного типа мало: им же отвечают на любой запрет доступа, а
/// переполнение останавливает исполнение. Поэтому нужен и названный предел окна.
fn over_plan_context(text: &str) -> bool {
    text.contains("permission_denied_error")
        && text.match_indices("up to ").any(|(at, phrase)| {
            let mut words = text[at + phrase.len()..].split_whitespace();
            words.next().is_some_and(is_token_count)
                && words.next().is_some_and(|word| word.starts_with("context"))
        })
}

/// Размер окна словом: «256k», «1m».
fn is_token_count(word: &str) -> bool {
    word.strip_suffix(['k', 'm'])
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Окно, названное в тексте отказа. Без названия — пятичасовое, как раньше.
pub fn limit_window(message: &str) -> LimitWindow {
    let text = message.to_lowercase();
    if text.contains("monthly") {
        LimitWindow::Monthly
    } else if text.contains("weekly") || text.contains("7-day") || text.contains("seven-day") {
        LimitWindow::Weekly
    } else {
        LimitWindow::FiveHour
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Текст `errorMessage` из записанной фикстуры: последняя ошибка хода.
    fn fixture_error(name: &str) -> String {
        let text = match name {
            "provider_limit" => {
                include_str!("../../../../../docs/stage0/evidence/pi/provider_limit.jsonl")
            }
            "provider_context" => {
                include_str!("../../../../../docs/stage0/evidence/pi/provider_context.jsonl")
            }
            other => panic!("unknown fixture {other}"),
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|frame| {
                frame
                    .pointer("/message/errorMessage")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .next_back()
            .expect("errorMessage in fixture")
    }

    #[test]
    fn the_recorded_429_is_a_provider_limit() {
        let message = fixture_error("provider_limit");
        assert!(message.starts_with("429:"), "{message}");
        assert_eq!(classify(&message), Some(ProviderFailure::Limit));
    }

    #[test]
    fn the_recorded_overflow_is_context_not_a_limit() {
        let message = fixture_error("provider_context");
        assert!(message.starts_with("400:"), "{message}");
        assert_eq!(classify(&message), Some(ProviderFailure::Context));
    }

    /// Отказ Kimi о квоте подписки: тип и фраза «reached your … usage limit».
    const KIMI_FIVE_HOUR: &str = "429: {\"message\":\"You've reached your 5-hour usage limit. Your quota will reset when the current 5-hour window ends. To continue now, purchase extra usage or upgrade your plan: https://www.kimi.com/settings/subscription?tab=quota\",\"type\":\"exceeded_current_quota_error\"}";

    #[test]
    fn kimi_quota_errors_are_limits_with_the_named_window() {
        let cases = [
            (KIMI_FIVE_HOUR, LimitWindow::FiveHour),
            (
                "429: {\"message\":\"You've reached your weekly usage limit. Your quota will reset when the current weekly (7-day) window ends.\",\"type\":\"exceeded_current_quota_error\"}",
                LimitWindow::Weekly,
            ),
            (
                "429: {\"message\":\"You've reached your 7-day usage limit. Your quota will reset when the current window ends.\",\"type\":\"exceeded_current_quota_error\"}",
                LimitWindow::Weekly,
            ),
            (
                "429: {\"message\":\"You've reached your monthly usage limit. Your quota will reset when the current monthly window ends.\",\"type\":\"exceeded_current_quota_error\"}",
                LimitWindow::Monthly,
            ),
        ];
        for (message, window) in cases {
            assert_eq!(classify(message), Some(ProviderFailure::Limit), "{message}");
            assert_eq!(limit_window(message), window, "{message}");
        }
    }

    /// Отказ Kimi: беседа длиннее окна, которое пускает тариф.
    const KIMI_PLAN_CONTEXT: &str = "403: {\"message\":\"Your current plan supports only k3.1-pro up to 256K context. 1M context is available on higher-tier Kimi Code plans. Upgrade: https://www.kimi.com/code?from=server_k31-pro_error#pricing\",\"type\":\"permission_denied_error\"}";

    #[test]
    fn kimi_plan_context_errors_are_context_not_a_limit() {
        let variants = [
            KIMI_PLAN_CONTEXT.to_owned(),
            KIMI_PLAN_CONTEXT.replace("k3.1-pro", "k4-turbo"),
            KIMI_PLAN_CONTEXT.replace("256K", "128K"),
            KIMI_PLAN_CONTEXT.replace("256K", "512K"),
            KIMI_PLAN_CONTEXT.replace(
                "www.kimi.com/code?from=server_k31-pro_error",
                "example.com/plans",
            ),
        ];
        for message in variants {
            assert_eq!(
                classify(&message),
                Some(ProviderFailure::Context),
                "{message}"
            );
        }
    }

    #[test]
    fn other_permission_denials_are_neither_limit_nor_context() {
        for message in [
            "403: {\"message\":\"forbidden\",\"type\":\"permission_denied_error\"}",
            "403: {\"message\":\"Your current plan does not include k3.1-pro. Upgrade: https://example.com\",\"type\":\"permission_denied_error\"}",
            // Слово «context» без предела «up to … context» переполнением не делает.
            "403: {\"message\":\"API key has no access in this context\",\"type\":\"permission_denied_error\"}",
            "403: {\"message\":\"Context caching is up to your plan\",\"type\":\"permission_denied_error\"}",
            // Та же фраза без отказа в доступе — не наш случай.
            "500: {\"message\":\"supports up to 256K context\",\"type\":\"server_error\"}",
        ] {
            assert_eq!(classify(message), None, "{message}");
        }
    }

    #[test]
    fn a_message_that_only_mentions_usage_is_not_a_limit() {
        let message =
            "429: {\"message\":\"Usage is high for this account\",\"type\":\"usage_notice\"}";
        assert_eq!(classify(message), None, "{message}");
    }

    #[test]
    fn other_limit_and_context_phrases_are_recognized() {
        for message in [
            "429: {\"error\":{\"message\":\"Rate limit reached for requests\"}}",
            "You exceeded your current quota, please check your plan",
            "insufficient_quota",
        ] {
            assert_eq!(classify(message), Some(ProviderFailure::Limit), "{message}");
        }
        for message in [
            "prompt is too long: 210000 tokens > 200000 maximum",
            "Input is too long for requested model.",
            "Please reduce the length of the messages.",
        ] {
            assert_eq!(
                classify(message),
                Some(ProviderFailure::Context),
                "{message}"
            );
        }
    }

    #[test]
    fn ordinary_failures_are_neither_limit_nor_context() {
        for message in [
            "500: internal server error",
            "401: invalid api key",
            "The request contains invalid parameters.",
            "connection reset by peer",
        ] {
            assert_eq!(classify(message), None, "{message}");
        }
    }
}
