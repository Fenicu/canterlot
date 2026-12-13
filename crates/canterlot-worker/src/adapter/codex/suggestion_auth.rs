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
const INCLUDED_PLANS: &[&str] = &[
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
const USAGE_BASED_PLANS: &[&str] = &[
    "self_serve_business_usage_based",
    "enterprise_cbp_usage_based",
    "enterprise_cbp_automation",
    "hc_consumption",
];
/// Состояния снимка лимитов, где путь уже ушёл в кредиты или в лимит рабочего пространства.
const CREDIT_REACHED_TYPES: &[&str] = &[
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
    match check(input) {
        Ok(()) => Eligibility::Eligible,
        Err(rejection) => Eligibility::Rejected(rejection),
    }
}

fn object(value: &Value) -> Result<&serde_json::Map<String, Value>, Rejection> {
    value.as_object().ok_or(Rejection::MalformedMetadata)
}

fn check(input: &Metadata<'_>) -> Result<(), Rejection> {
    if input.trusted_cli_version != SUPPORTED_CLI_VERSION {
        return Err(Rejection::WrongCliVersion);
    }
    let limits_age = input
        .checked_at_ms
        .checked_sub(input.limits_observed_at_ms)
        .ok_or(Rejection::StaleLimits)?;
    if limits_age > MAX_LIMITS_AGE_MS {
        return Err(Rejection::StaleLimits);
    }
    let (plan, account_id) = check_account(input.account_read)?;
    check_config(input.config_read)?;
    check_thread_provider(input.thread)?;
    check_rate_limits(input.rate_limits_read, plan, account_id)?;
    Ok(())
}

/// Аккаунт ChatGPT включённого тарифа; возвращает его план и проверяет привязку
/// рабочего пространства из того же ответа.
fn check_account(account_read: &Value) -> Result<(&str, &str), Rejection> {
    let read = object(account_read)?;
    let account = match read.get("account") {
        None | Some(Value::Null) => return Err(Rejection::MissingAccount),
        Some(account) => object(account)?,
    };
    match account.get("type") {
        Some(Value::String(kind)) if kind == "chatgpt" => {}
        Some(Value::String(kind))
            if matches!(kind.as_str(), "apiKey" | "amazonBedrock" | "gcp") =>
        {
            return Err(Rejection::NonChatgptAccount);
        }
        Some(Value::String(_)) => return Err(Rejection::UnknownAccount),
        _ => return Err(Rejection::MalformedMetadata),
    }
    // Схема ChatgptAccount требует email (может быть null): без поля ответ не наш.
    match account.get("email") {
        Some(Value::Null | Value::String(_)) => {}
        _ => return Err(Rejection::MalformedMetadata),
    }
    let plan = match account.get("planType") {
        None | Some(Value::Null) => return Err(Rejection::MissingPlan),
        Some(Value::String(plan)) if USAGE_BASED_PLANS.contains(&plan.as_str()) => {
            return Err(Rejection::UsageBasedPlan);
        }
        Some(Value::String(plan)) if INCLUDED_PLANS.contains(&plan.as_str()) => plan.as_str(),
        Some(Value::String(_)) => return Err(Rejection::UnknownPlan),
        Some(_) => return Err(Rejection::MalformedMetadata),
    };
    match read.get("userId") {
        Some(Value::String(user)) if !user.is_empty() => {}
        None | Some(Value::Null) | Some(Value::String(_)) => {
            return Err(Rejection::MissingUserId);
        }
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match read.get("requiresOpenaiAuth") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err(Rejection::OpenAiAuthNotRequired),
        _ => return Err(Rejection::MalformedMetadata),
    }
    let routing = match read.get("workspaceRouting") {
        None | Some(Value::Null) => return Err(Rejection::MissingWorkspaceRouting),
        Some(routing) => object(routing)?,
    };
    let account_id = check_account_binding(routing)?;
    Ok((plan, account_id))
}

/// Привязка к рабочему пространству: официальный бэкенд и допустимая политика
/// маршрутизации; сам идентификатор сверяет чтение лимитов.
fn check_account_binding(routing: &serde_json::Map<String, Value>) -> Result<&str, Rejection> {
    let account_id = match routing.get("chatgptAccountId") {
        Some(Value::String(id)) if !id.is_empty() => id.as_str(),
        None | Some(Value::Null) | Some(Value::String(_)) => {
            return Err(Rejection::MissingWorkspaceRouting);
        }
        Some(_) => return Err(Rejection::MalformedMetadata),
    };
    match routing.get("backendOrigin") {
        Some(Value::String(origin))
            if CHATGPT_BACKEND_ORIGINS.contains(&origin.trim_end_matches('/')) => {}
        Some(Value::String(_)) => return Err(Rejection::NonOfficialBackendOrigin),
        _ => return Err(Rejection::MalformedMetadata),
    }
    match routing.get("accountRoutingOverride") {
        Some(Value::String(kind)) if matches!(kind.as_str(), "NO_CONSTRAINT" | "us" | "us_cr") => {
            Ok(account_id)
        }
        _ => Err(Rejection::MalformedMetadata),
    }
}

fn check_config(config_read: &Value) -> Result<(), Rejection> {
    let read = object(config_read)?;
    let config = match read.get("config") {
        Some(config) => object(config)?,
        None => return Err(Rejection::MalformedMetadata),
    };
    // Отсутствие `model_provider` в слоях — штатно: загрузка применяет
    // встроенный поставщик OpenAI; решает сверка с thread ниже.
    match config.get("model_provider") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if id == OPENAI_PROVIDER_ID => {}
        Some(Value::String(_)) => return Err(Rejection::WrongProvider),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match config.get("forced_login_method") {
        None | Some(Value::Null) => {}
        Some(Value::String(kind)) if kind == "chatgpt" => {}
        Some(Value::String(_)) => return Err(Rejection::ForcedLoginMethod),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    // Оба адреса живут в дополнительной плоской части ответа config/read:
    // встроенный поставщик берёт их как есть, поэтому любой чужой — прокси-маршрут.
    match config.get("openai_base_url") {
        None | Some(Value::Null) => {}
        Some(Value::String(url)) if url.trim_end_matches('/') == CHATGPT_CODEX_BASE_URL => {}
        Some(Value::String(_)) => return Err(Rejection::ProxyEndpoint),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match config.get("chatgpt_base_url") {
        None | Some(Value::Null) => {}
        Some(Value::String(url))
            if [
                "https://chatgpt.com/backend-api",
                "https://gov.chatgpt.com/backend-api",
            ]
            .contains(&url.trim_end_matches('/')) => {}
        Some(Value::String(_)) => return Err(Rejection::ProxyEndpoint),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match config.get("model_providers") {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(Rejection::MalformedMetadata),
    }
}

fn check_thread_provider(thread: &Value) -> Result<(), Rejection> {
    let thread = object(thread)?;
    match thread.get("modelProvider") {
        None | Some(Value::Null) => Err(Rejection::MissingThreadProvider),
        Some(Value::String(id)) if id == OPENAI_PROVIDER_ID => Ok(()),
        Some(Value::String(_)) => Err(Rejection::WrongProvider),
        Some(_) => Err(Rejection::MalformedMetadata),
    }
}

/// Чтение лимитов того же аккаунта: сервер разрешил обычный включённый объём,
/// план совпал, а состояние не ушло в кредиты и не закрыто контролем расходов.
fn check_rate_limits(
    rate_limits_read: &Value,
    plan: &str,
    account_id: &str,
) -> Result<(), Rejection> {
    let read = object(rate_limits_read)?;
    match read.get("ordinaryUsageAllowed") {
        Some(Value::Bool(true)) => {}
        Some(Value::Bool(false)) => return Err(Rejection::OrdinaryUsageBlocked),
        None | Some(Value::Null) => return Err(Rejection::OrdinaryUsageUnknown),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    // Чтение лимитов обязано быть чтением того же рабочего пространства,
    // что назвал account/read; идентификатор никуда не пишется и не хешируется.
    match read.get("accountId") {
        Some(Value::String(id)) if id == account_id => {}
        None | Some(Value::Null) | Some(Value::String(_)) => {
            return Err(Rejection::AccountBindingMismatch);
        }
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    let snapshot = match read.get("rateLimits") {
        None | Some(Value::Null) => return Err(Rejection::MissingRateLimits),
        Some(snapshot) => object(snapshot)?,
    };
    check_snapshot(snapshot, plan)?;
    if let Some(by_id) = read.get("rateLimitsByLimitId")
        && !by_id.is_null()
    {
        let by_id = object(by_id)?;
        match by_id.get("codex") {
            None | Some(Value::Null) => return Err(Rejection::NonCodexLimit),
            Some(snapshot) => check_snapshot(object(snapshot)?, plan)?,
        }
    }
    Ok(())
}

fn check_snapshot(snapshot: &serde_json::Map<String, Value>, plan: &str) -> Result<(), Rejection> {
    match snapshot.get("limitId") {
        None | Some(Value::Null) => {}
        Some(Value::String(id)) if id == "codex" => {}
        Some(Value::String(_)) => return Err(Rejection::NonCodexLimit),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match snapshot.get("planType") {
        Some(Value::String(snapshot_plan)) if snapshot_plan == plan => {}
        None | Some(Value::Null) | Some(Value::String(_)) => {
            return Err(Rejection::PlanMismatch);
        }
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match snapshot.get("spendControlReached") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => return Err(Rejection::SpendControlReached),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match snapshot.get("rateLimitReachedType") {
        None | Some(Value::Null) => {}
        Some(Value::String(kind)) if kind == "rate_limit_reached" => {}
        Some(Value::String(kind)) if CREDIT_REACHED_TYPES.contains(&kind.as_str()) => {
            return Err(Rejection::CreditsDepleted);
        }
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    if let Some(credits) = snapshot.get("credits")
        && !credits.is_null()
    {
        object(credits)?;
    }
    let mut window_seen = false;
    for key in ["primary", "secondary"] {
        match snapshot.get(key) {
            None | Some(Value::Null) => {}
            Some(window) => {
                let window = object(window)?;
                match window.get("usedPercent") {
                    Some(Value::Number(used)) if used.as_f64().is_some_and(f64::is_finite) => {
                        window_seen = true;
                    }
                    _ => return Err(Rejection::MalformedMetadata),
                }
            }
        }
    }
    if window_seen {
        Ok(())
    } else {
        Err(Rejection::MissingRateLimits)
    }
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

    fn base_fixture() -> Fixture {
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
        let mut fixture = base_fixture();
        // `cliVersion` треда не доказательство: чужая запись в thread не мешает,
        // а отсутствие `model_provider` в слоях конфига — штатный путь
        // (встроенный поставщик применяется при загрузке).
        fixture.thread["cliVersion"] = json!("0.0.0");
        fixture.config_read["config"]
            .as_object_mut()
            .unwrap()
            .remove("model_provider");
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
        let mut fixture = base_fixture();
        fixture.trusted_cli_version = "0.177.3";
        rejected(&fixture, Rejection::WrongCliVersion);
    }

    #[test]
    fn stale_or_future_limits_are_rejected() {
        let mut fixture = base_fixture();
        fixture.checked_at_ms = OBSERVED + MAX_LIMITS_AGE_MS + 1;
        rejected(&fixture, Rejection::StaleLimits);
        let mut fixture = base_fixture();
        fixture.limits_observed_at_ms = OBSERVED + 1;
        fixture.checked_at_ms = OBSERVED;
        rejected(&fixture, Rejection::StaleLimits);
    }

    #[test]
    fn non_chatgpt_accounts_are_rejected() {
        for account_type in ["apiKey", "amazonBedrock", "gcp"] {
            let mut fixture = base_fixture();
            fixture.account_read["account"] = json!({"type": account_type});
            rejected(&fixture, Rejection::NonChatgptAccount);
        }
        let mut fixture = base_fixture();
        fixture.account_read["account"] = json!(null);
        rejected(&fixture, Rejection::MissingAccount);
        let mut fixture = base_fixture();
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
            let mut fixture = base_fixture();
            fixture.account_read["account"]["planType"] = json!(plan);
            rejected(&fixture, expected);
        }
        let mut fixture = base_fixture();
        fixture.account_read["account"]
            .as_object_mut()
            .unwrap()
            .remove("planType");
        rejected(&fixture, Rejection::MissingPlan);
    }

    #[test]
    fn a_plan_that_disagrees_with_the_limits_snapshot_is_a_stale_profile() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["planType"] = json!("team");
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["planType"] = json!("team");
        rejected(&fixture, Rejection::PlanMismatch);
        // Тоже противоречие: по идентификаторам лимита нет снимка codex.
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimitsByLimitId"] = json!({"other": {}});
        rejected(&fixture, Rejection::NonCodexLimit);
    }

    #[test]
    fn missing_user_or_openai_auth_requirement_is_rejected() {
        let mut fixture = base_fixture();
        fixture.account_read["userId"] = json!(null);
        rejected(&fixture, Rejection::MissingUserId);
        let mut fixture = base_fixture();
        fixture.account_read["requiresOpenaiAuth"] = json!(false);
        rejected(&fixture, Rejection::OpenAiAuthNotRequired);
    }

    #[test]
    fn unbound_or_foreign_workspace_routing_is_rejected() {
        let mut fixture = base_fixture();
        fixture.account_read["workspaceRouting"] = json!(null);
        rejected(&fixture, Rejection::MissingWorkspaceRouting);
        let mut fixture = base_fixture();
        fixture.account_read["workspaceRouting"]["backendOrigin"] =
            json!("https://proxy.example.com");
        rejected(&fixture, Rejection::NonOfficialBackendOrigin);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["accountId"] = json!("another-account");
        rejected(&fixture, Rejection::AccountBindingMismatch);
    }

    #[test]
    fn blocked_or_unknown_ordinary_usage_is_rejected() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["ordinaryUsageAllowed"] = json!(false);
        rejected(&fixture, Rejection::OrdinaryUsageBlocked);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["ordinaryUsageAllowed"] = json!(null);
        rejected(&fixture, Rejection::OrdinaryUsageUnknown);
        let mut fixture = base_fixture();
        fixture
            .rate_limits_read
            .as_object_mut()
            .unwrap()
            .remove("ordinaryUsageAllowed");
        rejected(&fixture, Rejection::OrdinaryUsageUnknown);
    }

    #[test]
    fn credit_and_spend_control_states_are_rejected() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["rateLimitReachedType"] =
            json!("workspace_owner_credits_depleted");
        rejected(&fixture, Rejection::CreditsDepleted);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["spendControlReached"] = json!(true);
        rejected(&fixture, Rejection::SpendControlReached);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["limitId"] = json!("other");
        rejected(&fixture, Rejection::NonCodexLimit);
    }

    #[test]
    fn a_provider_named_like_the_official_one_is_still_not_the_builtin() {
        let mut fixture = base_fixture();
        fixture.config_read["config"]["model_provider"] = json!("openai-custom");
        fixture.config_read["config"]["model_providers"] =
            json!({"openai-custom": {"name": "OpenAI"}});
        fixture.thread["modelProvider"] = json!("openai-custom");
        rejected(&fixture, Rejection::WrongProvider);
        // Конфиг обещает встроенный, а thread фактически на другом поставщике.
        let mut fixture = base_fixture();
        fixture.thread["modelProvider"] = json!("custom");
        rejected(&fixture, Rejection::WrongProvider);
        let mut fixture = base_fixture();
        fixture
            .thread
            .as_object_mut()
            .unwrap()
            .remove("modelProvider");
        rejected(&fixture, Rejection::MissingThreadProvider);
    }

    #[test]
    fn endpoint_overrides_away_from_chatgpt_are_rejected() {
        let mut fixture = base_fixture();
        fixture.config_read["config"]["openai_base_url"] = json!("https://api.openai.com/v1");
        rejected(&fixture, Rejection::ProxyEndpoint);
        let mut fixture = base_fixture();
        fixture.config_read["config"]["chatgpt_base_url"] =
            json!("https://proxy.example.com/backend-api/");
        rejected(&fixture, Rejection::ProxyEndpoint);
    }

    #[test]
    fn a_forced_api_login_contradicts_a_chatgpt_account() {
        let mut fixture = base_fixture();
        fixture.config_read["config"]["forced_login_method"] = json!("api");
        rejected(&fixture, Rejection::ForcedLoginMethod);
    }

    #[test]
    fn missing_snapshot_or_malformed_types_are_rejected() {
        let mut fixture = base_fixture();
        fixture
            .rate_limits_read
            .as_object_mut()
            .unwrap()
            .remove("rateLimits");
        rejected(&fixture, Rejection::MissingRateLimits);
        let mut fixture = base_fixture();
        fixture.account_read["account"]["planType"] = json!(42);
        rejected(&fixture, Rejection::MalformedMetadata);
        let mut fixture = base_fixture();
        fixture.config_read["config"]["openai_base_url"] = json!(42);
        rejected(&fixture, Rejection::MalformedMetadata);
    }

    // Ревизия №210: положительный ordinaryUsageAllowed сам по себе не закрывает
    // кредиты, достигнутый лимит и баннер восстановления бэкенда.
    #[test]
    fn an_ordinary_flag_with_recovery_signals_is_not_enough() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["credits"]["hasCredits"] = json!(true);
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["credits"]["hasCredits"] =
            json!(true);
        assert!(!check(&fixture).is_eligible());

        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["credits"]["unlimited"] = json!(true);
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["credits"]["unlimited"] =
            json!(true);
        assert!(!check(&fixture).is_eligible());

        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]["rateLimitReachedType"] =
            json!("rate_limit_reached");
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["rateLimitReachedType"] =
            json!("rate_limit_reached");
        assert!(!check(&fixture).is_eligible());

        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimitUpsell"] = json!({"bannerType": "recovery"});
        assert!(!check(&fixture).is_eligible());
    }
}
