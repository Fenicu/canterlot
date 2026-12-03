//! Коды запуска и выхода Pi и разбор отказов провайдера.
//! Текст ошибок Pi остаётся в диагностике; наружу идут коды и события лимита или
//! переполнения контекста, общие с остальными адаптерами.

use super::install::PiInstallError;
use super::process::PiStartError;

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
        PiStartError::Io(_) | PiStartError::NoPid => "cli_launch_failed",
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
    if CONTEXT_TEXTS.iter().any(|pattern| text.contains(pattern)) {
        return Some(ProviderFailure::Context);
    }
    if LIMIT_TEXTS.iter().any(|pattern| text.contains(pattern)) {
        return Some(ProviderFailure::Limit);
    }
    None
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
