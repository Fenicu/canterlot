//! Реестр подписок с квотой: имена, окна лимитов, логотип и участие в оплате. Порядок строк —
//! порядок показа по умолчанию. Соседний `subscriptions` — это подписки WSS, не они.

use crate::limits::Window;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct Subscription {
    pub id: &'static str,
    pub label: &'static str,
    pub short_label: &'static str,
    /// Ключ логотипа PWA (`web/src/lib/vendors/logos/<vendor>.svg`).
    pub vendor: &'static str,
    pub windows: &'static [Window],
    /// У подписки есть день оплаты, который вводит владелец.
    pub billing: bool,
}

pub const SUBSCRIPTIONS: [Subscription; 4] = [
    Subscription {
        id: "claude",
        label: "Claude Max",
        short_label: "Claude",
        vendor: "anthropic",
        windows: &[Window::FiveHour, Window::Weekly, Window::WeeklyFable],
        billing: true,
    },
    Subscription {
        id: "codex",
        label: "ChatGPT",
        short_label: "Codex",
        vendor: "openai",
        windows: &[Window::FiveHour, Window::Weekly],
        billing: true,
    },
    Subscription {
        id: "opencode",
        label: "OpenCode Go",
        short_label: "OpenCode",
        vendor: "opencode",
        windows: &[Window::FiveHour, Window::Weekly, Window::Monthly],
        billing: true,
    },
    Subscription {
        id: "kimi",
        label: "Kimi",
        short_label: "Kimi",
        vendor: "kimi",
        windows: &[Window::FiveHour, Window::Monthly],
        billing: true,
    },
];

/// Подписка по id реестра.
pub fn by_id(id: &str) -> Option<&'static Subscription> {
    SUBSCRIPTIONS
        .iter()
        .find(|subscription| subscription.id == id)
}

/// Название тарифа для показа из того, что назвал источник: к короткому имени добавляется
/// продукт подписки. Хранится исходное значение, подпись собирается при чтении.
pub fn plan_label(provider: &str, raw: &str) -> String {
    let capitalised = || {
        let mut rest = raw.chars();
        rest.next()
            .map(|first| first.to_uppercase().chain(rest).collect::<String>())
            .unwrap_or_default()
    };
    match provider {
        "codex" => format!("ChatGPT {}", capitalised()),
        // Источник Claude обычно называет тариф вместе с продуктом.
        "claude"
            if !raw
                .get(..7)
                .is_some_and(|head| head.eq_ignore_ascii_case("claude ")) =>
        {
            format!("Claude {}", capitalised())
        }
        _ => raw.to_owned(),
    }
}

/// Чью квоту тратит пара харнесс + модель. `None` — подписки с квотой за парой нет, и лимиты
/// не проверяются. Только про квоту: факты сессий по-прежнему приписываются харнессу.
pub fn subscription_of(harness: &str, model: &str) -> Option<&'static Subscription> {
    let id = match canterlot_proto::harness::provider_of(harness)? {
        "claude" => "claude",
        "codex" => "codex",
        "opencode" if model.starts_with("opencode-go/") => "opencode",
        "pi" if model.starts_with("kimi-coding/") => "kimi",
        _ => return None,
    };
    by_id(id)
}

/// Сколько подписок участвует в оплате.
pub const BILLING_COUNT: usize = {
    let mut count = 0;
    let mut index = 0;
    while index < SUBSCRIPTIONS.len() {
        if SUBSCRIPTIONS[index].billing {
            count += 1;
        }
        index += 1;
    }
    count
};

/// Пары `(id, label)` подписок с оплатой в порядке реестра.
pub const fn billing_pairs() -> [(&'static str, &'static str); BILLING_COUNT] {
    let mut pairs = [("", ""); BILLING_COUNT];
    let mut filled = 0;
    let mut index = 0;
    while index < SUBSCRIPTIONS.len() {
        let subscription = &SUBSCRIPTIONS[index];
        if subscription.billing {
            pairs[filled] = (subscription.id, subscription.label);
            filled += 1;
        }
        index += 1;
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_label_names_the_product_of_the_subscription() {
        for (provider, raw, expected) in [
            ("codex", "plus", "ChatGPT Plus"),
            ("codex", "pro", "ChatGPT Pro"),
            ("claude", "Claude Max 20x", "Claude Max 20x"),
            ("claude", "claude Max", "claude Max"),
            ("claude", "max", "Claude Max"),
            ("claude", "Claudette", "Claude Claudette"),
            ("kimi", "moderato", "moderato"),
            ("unknown", "plan", "plan"),
        ] {
            assert_eq!(plan_label(provider, raw), expected, "{provider} {raw}");
        }
    }

    #[test]
    fn quota_belongs_to_the_subscription_of_the_harness_and_model() {
        for (harness, model, expected) in [
            ("claude_code", "opus[1m]", Some("claude")),
            ("codex", "gpt-6.1-sol", Some("codex")),
            (
                "opencode",
                "opencode-go/deepseek-v4.1-flash",
                Some("opencode"),
            ),
            ("pi", "kimi-coding/k3", Some("kimi")),
            ("pi", "mock/gemma", None),
            ("opencode", "anthropic/claude-opus", None),
            ("unknown", "kimi-coding/k3", None),
        ] {
            assert_eq!(
                subscription_of(harness, model).map(|s| s.id),
                expected,
                "{harness} {model}"
            );
        }
    }
}
