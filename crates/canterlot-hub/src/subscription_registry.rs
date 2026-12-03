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
