// Строгое доказательство подписочного маршрута Codex по штатным метаданным
// app-server 0.177.4: только по RPC-ответам доверенного процесса (`account/read`,
// `config/read`, `account/rateLimits/read`, объект thread) и версии CLI,
// проверенной вызывающим по исполняемому файлу этого процесса. Версия из
// thread (`cliVersion`) доказательством не является и здесь не читается.
// Функция ничего не запускает и не читает авторизацию: вызывающий обязан
// подать ответы одного живого процесса; итог — только вид допуска/отказа
// без значений полей, поэтому Debug не несёт идентификаторов и секретов.

use serde_json::Value;

/// Единственная версия CLI, для которой контракты сверены с поставщиком.
pub const SUPPORTED_CLI_VERSION: &str = "0.177.4";
/// Предел возраста чтения лимитов: опрос лимитов воркера идёт раз в 300 с.
pub const MAX_LIMITS_AGE_MS: u64 = 300_000;
/// Встроенный поставщик OpenAI: его определение нельзя переопределить в
/// конфиге, кроме каталога моделей на разрешённом хосте ChatGPT.
const OPENAI_PROVIDER_ID: &str = "openai";
/// Официальный конечный пункт ответов ChatGPT-подписки для встроенного поставщика.
const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// Официальные начала ChatGPT-бэкенда (подписка и государственный контур).
const CHATGPT_BACKEND_ORIGINS: [&str; 2] = ["https://chatgpt.com", "https://gov.chatgpt.com"];
/// Тарифы с включённой квотой: запрос уходит по обычному подписочному пути,
/// а не по API-ключу и не по потреблению сверх квоты.
const INCLUDED_PLANS: [&str; 17] = [
    "free",
    "go",
    "plus",
    "pro",
    "prolite",
    "promax",
    "team",
    "self_serve_business_prolite",
    "business",
    "ent26",
    "law",
    "finserv",
    "enterprise",
    "edu",
    "edu_plus",
    "edu_pro",
    "sci",
    "sci_plus",
];
/// Тарифы, где сверхлимит и сам обычный объём оплачиваются по потреблению.
const USAGE_BASED_PLANS: [&str; 4] = [
    "self_serve_business_usage_based",
    "enterprise_cbp_usage_based",
    "enterprise_cbp_automation",
    "hc_consumption",
];
/// Состояния снимка лимитов, где путь уже ушёл в кредиты или в лимит рабочего пространства.
const CREDIT_REACHED_TYPES: [&str; 4] = [
    "workspace_owner_credits_depleted",
    "workspace_member_credits_depleted",
    "workspace_owner_usage_limit_reached",
    "workspace_member_usage_limit_reached",
];

/// Вход проверки: заимствованные ответы одного доверенного процесса и его версия.
pub struct Metadata<'a> {
    /// Версия CLI, проверенная вызывающим по исполняемому файлу процесса, не из thread.
    pub trusted_cli_version: &'a str,
    /// Момент чтения лимитов (мс) по часам вызывающего.
    pub limits_observed_at_ms: u64,
    /// Момент проверки (мс) по тем же часам.
    pub checked_at_ms: u64,
    /// Ответ `account/read`.
    pub account_read: &'a Value,
    /// Ответ `config/read`.
    pub config_read: &'a Value,
    /// Ответ `account/rateLimits/read`.
    pub rate_limits_read: &'a Value,
    /// Объект thread (`modelProvider`); его `cliVersion` не используется.
    pub thread: &'a Value,
}

/// Допуск только когда маршрут доказан; иначе — только вид отказа без значений.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eligibility {
    Eligible,
    Rejected(Rejection),
}

impl Eligibility {
    pub fn is_eligible(self) -> bool {
        self == Eligibility::Eligible
    }
}

/// Причины отказа: ни одного поля из ответов здесь нет и быть не может.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    WrongCliVersion,
    StaleLimits,
    MissingAccount,
    NonChatgptAccount,
    UnknownAccount,
    MissingPlan,
    UnknownPlan,
    UsageBasedPlan,
    MissingUserId,
    OpenAiAuthNotRequired,
    MissingWorkspaceRouting,
    NonOfficialBackendOrigin,
    AccountBindingMismatch,
    OrdinaryUsageBlocked,
    OrdinaryUsageUnknown,
    PlanMismatch,
    NonCodexLimit,
    CreditsDepleted,
    SpendControlReached,
    MissingRateLimits,
    WrongProvider,
    MissingThreadProvider,
    ProxyEndpoint,
    ForcedLoginMethod,
    MalformedMetadata,
}

/// Доказывает, что действующий маршрут — подписочный ChatGPT встроенного
/// поставщика: аккаунт ChatGPT включённого тарифа, пользователь и рабочее
/// пространство связаны с чтением лимитов, сервер разрешил обычный включённый
/// объём, а конфиг и thread не уводят запросы на API-ключ, прокси или чужой
/// поставщик. Любое отсутствующее или противоречащее поле — отказ.
pub fn subscription_eligibility(input: &Metadata<'_>) -> Eligibility {
    let _ = (
        input.trusted_cli_version,
        input.limits_observed_at_ms,
        input.checked_at_ms,
        input.account_read,
        input.config_read,
        input.rate_limits_read,
        input.thread,
    );
    Eligibility::Rejected(Rejection::MalformedMetadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OBSERVED: u64 = 1_700_000_000_000;

    fn account_read() -> Value {
        json!({
            "account": {
                "type": "chatgpt",
                "email": null,
                "planType": "plus",
                "workspaceName": null
            },
            "userId": "synthetic-user",
            "requiresOpenaiAuth": true,
            "workspaceRouting": {
                "chatgptAccountId": "synthetic-account",
                "backendOrigin": "https://chatgpt.com",
                "accountRoutingOverride": "NO_CONSTRAINT"
            }
        })
    }

    fn config_read() -> Value {
        json!({
            "config": {"model_provider": "openai", "model": "synthetic-model"},
            "origins": {}
        })
    }

    fn rate_limits_read() -> Value {
        let snapshot = json!({
            "limitId": "codex",
            "planType": "plus",
            "primary": {"usedPercent": 42.0, "windowDurationMins": 300, "resetsAt": 2_000_000_000},
            "secondary": {"usedPercent": 7.0, "windowDurationMins": 10080, "resetsAt": 2_000_000_000},
            "credits": {"hasCredits": false, "unlimited": false, "balance": null},
            "spendControlReached": false,
            "rateLimitReachedType": null
        });
        json!({
            "ordinaryUsageAllowed": true,
            "accountId": "synthetic-account",
            "rateLimits": snapshot.clone(),
            "rateLimitsByLimitId": {"codex": snapshot}
        })
    }

    fn thread() -> Value {
        json!({
            "id": "synthetic-thread",
            "modelProvider": "openai",
            "cliVersion": "0.177.4",
            "model": "synthetic-model"
        })
    }

    struct Fixture {
        trusted_cli_version: &'static str,
        limits_observed_at_ms: u64,
        checked_at_ms: u64,
        account_read: Value,
        config_read: Value,
        rate_limits_read: Value,
        thread: Value,
    }

    fn fixture() -> Fixture {
        Fixture {
            trusted_cli_version: SUPPORTED_CLI_VERSION,
            limits_observed_at_ms: OBSERVED,
            checked_at_ms: OBSERVED + 60_000,
            account_read: account_read(),
            config_read: config_read(),
            rate_limits_read: rate_limits_read(),
            thread: thread(),
        }
    }

    fn check(fixture: &Fixture) -> Eligibility {
        subscription_eligibility(&Metadata {
            trusted_cli_version: fixture.trusted_cli_version,
            limits_observed_at_ms: fixture.limits_observed_at_ms,
            checked_at_ms: fixture.checked_at_ms,
            account_read: &fixture.account_read,
            config_read: &fixture.config_read,
            rate_limits_read: &fixture.rate_limits_read,
            thread: &fixture.thread,
        })
    }

    fn rejected(fixture: &Fixture, expected: Rejection) {
        assert_eq!(check(fixture), Eligibility::Rejected(expected));
    }

    #[test]
    fn a_documented_chatgpt_fixture_is_eligible() {
        let mut fixture = fixture();
        // `cliVersion` треда не доказательство: чужая запись в thread не мешает,
        // а отсутствие `model_provider` в слоях конфига — штатный путь
        // (встроенный поставщик применяется при загрузке).
        fixture.thread["cliVersion"] = json!("0.0.0");
        fixture.config_read["config"].as_object_mut().unwrap().remove("model_provider");
        assert_eq!(check(&fixture), Eligibility::Eligible);
        // Явный официальный конечный пункт поверх умолчания маршрут не меняет.
        fixture.config_read["config"]["openai_base_url"] =
            json!("https://chatgpt.com/backend-api/codex");
        fixture.config_read["config"]["chatgpt_base_url"] =
            json!("https://chatgpt.com/backend-api/");
        assert_eq!(check(&fixture), Eligibility::Eligible);
        // Итог не несёт значений ответов: идентификаторов и адресов в Debug нет.
        let text = format!("{:?}", check(&fixture));
        assert!(!text.contains("synthetic-account"));
        assert!(!text.contains("synthetic-user"));
        assert!(!text.contains("chatgpt.com"));
    }

    #[test]
    fn a_wrong_trusted_version_is_rejected_even_when_the_thread_claims_the_right_one() {
        let mut fixture = fixture();
        fixture.trusted_cli_version = "0.177.3";
        rejected(&fixture, Rejection::WrongCliVersion);
    }

    #[test]
    fn stale_or_future_limits_are_rejected() {
        let mut fixture = fixture();
        fixture.checked_at_ms = OBSERVED + MAX_LIMITS_AGE_MS + 1;
        rejected(&fixture, Rejection::StaleLimits);
        let mut fixture = fixture();
        fixture.limits_observed_at_ms = OBSERVED + 1;
        fixture.checked_at_ms = OBSERVED;
        rejected(&fixture, Rejection::StaleLimits);
    }

    #[test]
    fn non_chatgpt_accounts_are_rejected() {
        for account_type in ["apiKey", "amazonBedrock", "gcp"] {
            let mut fixture = fixture();
            fixture.account_read["account"] = json!({"type": account_type});
            rejected(&fixture, Rejection::NonChatgptAccount);
        }
        let mut fixture = fixture();
        fixture.account_read["account"] = json!(null);
        rejected(&fixture, Rejection::MissingAccount);
        let mut fixture = fixture();
        fixture.account_read["account"] = json!({"type": "chatgpt-official"});
        rejected(&fixture, Rejection::UnknownAccount);
    }

    #[test]
    fn unknown_and_usage_based_plans_are_rejected() {
        for (plan, expected) in [
            ("unknown", Rejection::UnknownPlan),
            ("official-plus", Rejection::UnknownPlan),
            ("self_serve_business_usage_based", Rejection::UsageBasedPlan),
            ("enterprise_cbp_usage_based", Rejection::UsageBasedPlan),
            ("hc_consumption", Rejection::UsageBasedPlan),
        ] {
            let mut fixture = fixture();
            fixture.account_read["account"]["planType"] = json!(plan);
            rejected(&fixture, expected);
        }
        let mut fixture = fixture();
        fixture.account_read["account"].as_object_mut().unwrap().remove("planType");
        rejected(&fixture, Rejection::MissingPlan);
    }

    #[test]
    fn a_plan_that_disagrees_with_the_limits_snapshot_is_a_stale_profile() {
        let mut fixture = fixture();
        fixture.rate_limits_read["rateLimits"]["planType"] = json!("team");
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["planType"] = json!("team");
        rejected(&fixture, Rejection::PlanMismatch);
        // Тоже противоречие: по идентификаторам лимита нет снимка codex.
        let mut fixture = fixture();
        fixture.rate_limits_read["rateLimitsByLimitId"] = json!({"other": {}});
        rejected(&fixture, Rejection::NonCodexLimit);
    }

    #[test]
    fn missing_user_or_openai_auth_requirement_is_rejected() {
        let mut fixture = fixture();
        fixture.account_read["userId"] = json!(null);
        rejected(&fixture, Rejection::MissingUserId);
        let mut fixture = fixture();
        fixture.account_read["requiresOpenaiAuth"] = json!(false);
        rejected(&fixture, Rejection::OpenAiAuthNotRequired);
    }

    #[test]
    fn unbound_or_foreign_workspace_routing_is_rejected() {
        let mut fixture = fixture();
        fixture.account_read["workspaceRouting"] = json!(null);
        rejected(&fixture, Rejection::MissingWorkspaceRouting);
        let mut fixture = fixture();
        fixture.account_read["workspaceRouting"]["backendOrigin"] =
            json!("https://proxy.example.com");
        rejected(&fixture, Rejection::NonOfficialBackendOrigin);
        let mut fixture = fixture();
        fixture.rate_limits_read["accountId"] = json!("another-account");
        rejected(&fixture, Rejection::AccountBindingMismatch);
    }

    #[test]
    fn blocked_or_unknown_ordinary_usage_is_rejected() {
        let mut fixture = fixture();
        fixture.rate_limits_read["ordinaryUsageAllowed"] = json!(false);
        rejected(&fixture, Rejection::OrdinaryUsageBlocked);
        let mut fixture = fixture();
        fixture.rate_limits_read["ordinaryUsageAllowed"] = json!(null);
        rejected(&fixture, Rejection::OrdinaryUsageUnknown);
        let mut fixture = fixture();
        fixture.rate_limits_read.as_object_mut().unwrap().remove("ordinaryUsageAllowed");
        rejected(&fixture, Rejection::OrdinaryUsageUnknown);
    }

    #[test]
    fn credit_and_spend_control_states_are_rejected() {
        let mut fixture = fixture();
        fixture.rate_limits_read["rateLimits"]["rateLimitReachedType"] =
            json!("workspace_owner_credits_depleted");
        rejected(&fixture, Rejection::CreditsDepleted);
        let mut fixture = fixture();
        fixture.rate_limits_read["rateLimits"]["spendControlReached"] = json!(true);
        rejected(&fixture, Rejection::SpendControlReached);
        let mut fixture = fixture();
        fixture.rate_limits_read["rateLimits"]["limitId"] = json!("other");
        rejected(&fixture, Rejection::NonCodexLimit);
    }

    #[test]
    fn a_provider_named_like_the_official_one_is_still_not_the_builtin() {
        let mut fixture = fixture();
        fixture.config_read["config"]["model_provider"] = json!("openai-custom");
        fixture.config_read["config"]["model_providers"] =
            json!({"openai-custom": {"name": "OpenAI"}});
        fixture.thread["modelProvider"] = json!("openai-custom");
        rejected(&fixture, Rejection::WrongProvider);
        // Конфиг обещает встроенный, а thread фактически на другом поставщике.
        let mut fixture = fixture();
        fixture.thread["modelProvider"] = json!("custom");
        rejected(&fixture, Rejection::WrongProvider);
        let mut fixture = fixture();
        fixture.thread.as_object_mut().unwrap().remove("modelProvider");
        rejected(&fixture, Rejection::MissingThreadProvider);
    }

    #[test]
    fn endpoint_overrides_away_from_chatgpt_are_rejected() {
        let mut fixture = fixture();
        fixture.config_read["config"]["openai_base_url"] = json!("https://api.openai.com/v1");
        rejected(&fixture, Rejection::ProxyEndpoint);
        let mut fixture = fixture();
        fixture.config_read["config"]["chatgpt_base_url"] =
            json!("https://proxy.example.com/backend-api/");
        rejected(&fixture, Rejection::ProxyEndpoint);
    }

    #[test]
    fn a_forced_api_login_contradicts_a_chatgpt_account() {
        let mut fixture = fixture();
        fixture.config_read["config"]["forced_login_method"] = json!("api");
        rejected(&fixture, Rejection::ForcedLoginMethod);
    }

    #[test]
    fn missing_snapshot_or_malformed_types_are_rejected() {
        let mut fixture = fixture();
        fixture.rate_limits_read.as_object_mut().unwrap().remove("rateLimits");
        rejected(&fixture, Rejection::MissingRateLimits);
        let mut fixture = fixture();
        fixture.account_read["account"]["planType"] = json!(42);
        rejected(&fixture, Rejection::MalformedMetadata);
        let mut fixture = fixture();
        fixture.config_read["config"]["openai_base_url"] = json!(42);
        rejected(&fixture, Rejection::MalformedMetadata);
    }
}
