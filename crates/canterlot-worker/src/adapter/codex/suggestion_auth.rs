// Узкое необходимое условие по метаданным Codex 0.177.4: в момент чтения
// сервер показал признаки обычного (включённого) объёма на ChatGPT-аккаунте.
// Это НЕ доказательство отсутствия платной доплаты: бит ordinaryUsageAllowed
// upstream берёт из текущего снимка лимита, а тождество аккаунта сверяет
// только на момент чтения; маршрут списания при внутренних повторах CLI,
// исчерпании квоты и фолбэках (в том числе Luna Reserve) здесь не доказан
// и не исключён. Результат честно называется наблюдением, а не допуском.
//
// Обязанности вызывающего вне этой проверки: чтение лимитов — с threadId
// именно этого треда и без supportsLunaReserve; ответы — от одного живого
// доверенного процесса с проверенной по исполняемому файлу версией CLI
// (thread.cliVersion доказательством не является и не читается); отдельно —
// фактические endpoint/profile/env и модель, применимые квоты конкретной
// модели и все пороги хаба. Платёж и перерасход эта проверка не доказывает.
//
// Функция ничего не запускает и не читает авторизацию. Итог — только вид
// наблюдения/отказа без значений полей: идентификаторы и секреты в Debug
// не попадают.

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
/// Официальное начало ChatGPT-бэкенда. Государственный (FedRAMP) контур сюда
/// не входит: upstream не выдаёт для него ordinaryUsageAllowed=true, и такое
/// сочетание на этой границе не поддержано.
const CHATGPT_BACKEND_ORIGIN: &str = "https://chatgpt.com";
/// Тарифы с включённой обычной квотой, для которых включённость объёма не
/// смешана с потреблением по факту. Бизнес-, корпоративные и учебные тарифы
/// на этой границе не доказаны (в них квота смешана с кредитами рабочего
/// пространства) и потому не перечислены: отказ здесь — не их оценка.
/// Дополнительно обычный объём обязан подтвердить сам сервер (см. ниже).
const INCLUDED_PLANS: &[&str] = &["free", "go", "plus", "pro", "prolite", "promax", "team"];
/// Тарифы, где сверхлимит и сам обычный объём оплачиваются по потреблению.
const USAGE_BASED_PLANS: &[&str] = &[
    "self_serve_business_usage_based",
    "enterprise_cbp_usage_based",
    "enterprise_cbp_automation",
    "hc_consumption",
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
    /// Ответ `account/rateLimits/read`, полученный с threadId текущего треда.
    pub rate_limits_read: &'a Value,
    /// Объект thread (`modelProvider`, `id`); его `cliVersion` не используется.
    pub thread: &'a Value,
    /// Значение threadId, с которым вызывающий читал лимиты; обязано совпасть с thread.id.
    pub rate_limits_thread_id: Option<&'a str>,
    /// Запрашивал ли вызывающий Luna Reserve (`supportsLunaReserve`); здесь допустимо только false.
    pub supports_luna_reserve: bool,
}

/// Наблюдение признаков обычного объёма в момент чтения — не допуск к списанию:
/// отсутствие перерасхода, фолбэков и повторов с другим счётом не доказано.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrdinaryUsageObservation {
    Observed,
    Rejected(Rejection),
}

/// Причины отказа: ни одного поля из ответов здесь нет и быть не может.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    WrongCliVersion,
    StaleLimits,
    LunaReserveUnsupported,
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
    ThreadBindingMismatch,
    OrdinaryUsageBlocked,
    OrdinaryUsageUnknown,
    PlanMismatch,
    NonCodexLimit,
    RateLimitReached,
    UpsellPresent,
    CreditsPresent,
    SpendControlReached,
    MissingRateLimits,
    MirrorsContradictory,
    WrongProvider,
    MissingThreadProvider,
    ProxyEndpoint,
    ForcedLoginMethod,
    MalformedMetadata,
}

/// Проверяет необходимые признаки обычного объёма по одному моменту чтения.
/// Любое отсутствующее, пустое, противоречащее или кредитное состояние —
/// отказ; положительный бит сам по себе сигналом восстановления не считается.
pub fn ordinary_usage_observation(input: &Metadata<'_>) -> OrdinaryUsageObservation {
    match check(input) {
        Ok(()) => OrdinaryUsageObservation::Observed,
        Err(rejection) => OrdinaryUsageObservation::Rejected(rejection),
    }
}

fn object(value: &Value) -> Result<&serde_json::Map<String, Value>, Rejection> {
    value.as_object().ok_or(Rejection::MalformedMetadata)
}

fn nonblank(value: &Value) -> Result<Option<&str>, Rejection> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Ok(Some(text.as_str())),
        Value::String(_) => Ok(None),
        _ => Err(Rejection::MalformedMetadata),
    }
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
    if input.supports_luna_reserve {
        return Err(Rejection::LunaReserveUnsupported);
    }
    let (plan, account_id) = check_account(input.account_read)?;
    check_config(input.config_read)?;
    let thread_id = check_thread(input.thread)?;
    if input.rate_limits_thread_id != Some(thread_id) {
        return Err(Rejection::ThreadBindingMismatch);
    }
    check_rate_limits(input.rate_limits_read, plan, account_id)
}

/// Аккаунт ChatGPT включённого тарифа; возвращает план и идентификатор
/// рабочего пространства из того же ответа для сверки с чтением лимитов.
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
        None | Some(Value::Null) => return Err(Rejection::MissingUserId),
        Some(user) => {
            if nonblank(user)?.is_none() {
                return Err(Rejection::MissingUserId);
            }
        }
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
    let account_id = check_workspace_routing(routing)?;
    Ok((plan, account_id))
}

/// Рабочее пространство: официальный бэкенд ChatGPT и допустимая политика
/// маршрутизации; идентификатор сверяет чтение лимитов.
fn check_workspace_routing(routing: &serde_json::Map<String, Value>) -> Result<&str, Rejection> {
    let account_id = match routing.get("chatgptAccountId") {
        None | Some(Value::Null) => return Err(Rejection::MissingWorkspaceRouting),
        Some(id) => match nonblank(id)? {
            Some(id) => id,
            None => return Err(Rejection::MissingWorkspaceRouting),
        },
    };
    match routing.get("backendOrigin") {
        Some(Value::String(origin)) if origin.trim_end_matches('/') == CHATGPT_BACKEND_ORIGIN => {}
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
            if url.trim_end_matches('/') == "https://chatgpt.com/backend-api" => {}
        Some(Value::String(_)) => return Err(Rejection::ProxyEndpoint),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match config.get("model_providers") {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(Rejection::MalformedMetadata),
    }
}

/// Thread обязан быть на встроенном поставщике; возвращает его id для
/// привязки thread-scoped чтения лимитов. `cliVersion` намеренно не читается.
fn check_thread(thread: &Value) -> Result<&str, Rejection> {
    let thread = object(thread)?;
    match thread.get("modelProvider") {
        None | Some(Value::Null) => return Err(Rejection::MissingThreadProvider),
        Some(Value::String(id)) if id == OPENAI_PROVIDER_ID => {}
        Some(Value::String(_)) => return Err(Rejection::WrongProvider),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    match thread.get("id") {
        Some(id) => nonblank(id)?.ok_or(Rejection::MalformedMetadata),
        None => Err(Rejection::MalformedMetadata),
    }
}

/// Чтение лимитов того же аккаунта в момент чтения: сервер разрешил обычный
/// объём, план совпал, зеркала снимков не противоречат, а состояние не
/// закрыто кредитом, баннером восстановления или контролем расходов.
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
        None | Some(Value::Null) => return Err(Rejection::AccountBindingMismatch),
        Some(id) => {
            if nonblank(id)? != Some(account_id) {
                return Err(Rejection::AccountBindingMismatch);
            }
        }
    }
    // Любой баннер восстановления upstream считает блокирующим: обычный бит
    // сам по себе восстановление не доказывает.
    match read.get("rateLimitUpsell") {
        None | Some(Value::Null) => {}
        Some(_) => return Err(Rejection::UpsellPresent),
    }
    let snapshot = match read.get("rateLimits") {
        None | Some(Value::Null) => return Err(Rejection::MissingRateLimits),
        Some(snapshot) => snapshot,
    };
    check_snapshot(object(snapshot)?, plan)?;
    // На точной версии byId всегда присутствует (Some в upstream) и зеркалит
    // основной снимок; отсутствие codex или расхождение зеркал — отказ.
    // rateLimitResetCredits сюда не относится: это не деньги и не кредиты.
    let by_id = match read.get("rateLimitsByLimitId") {
        None | Some(Value::Null) => return Err(Rejection::MissingRateLimits),
        Some(by_id) => object(by_id)?,
    };
    let mirror = match by_id.get("codex") {
        None | Some(Value::Null) => return Err(Rejection::MissingRateLimits),
        Some(mirror) => mirror,
    };
    check_snapshot(object(mirror)?, plan)?;
    if mirror != snapshot {
        return Err(Rejection::MirrorsContradictory);
    }
    Ok(())
}

fn check_snapshot(snapshot: &serde_json::Map<String, Value>, plan: &str) -> Result<(), Rejection> {
    match snapshot.get("limitId") {
        Some(Value::String(id)) if id == "codex" => {}
        None | Some(Value::Null) | Some(Value::String(_)) => {
            return Err(Rejection::NonCodexLimit);
        }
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
    // Любое непустое состояние лимита upstream считает блокирующим
    // восстановлением; сюда входит и обычный rate_limit_reached.
    match snapshot.get("rateLimitReachedType") {
        None | Some(Value::Null) => {}
        Some(Value::String(_)) => return Err(Rejection::RateLimitReached),
        Some(_) => return Err(Rejection::MalformedMetadata),
    }
    check_credits(snapshot)?;
    let mut window_seen = false;
    for key in ["primary", "secondary"] {
        match snapshot.get(key) {
            None | Some(Value::Null) => {}
            Some(window) => {
                check_window(object(window)?)?;
                window_seen = true;
            }
        }
    }
    if window_seen {
        Ok(())
    } else {
        Err(Rejection::MissingRateLimits)
    }
}

/// Кредиты снимка: чистое отсутствие — единственное проходное состояние.
/// Доступные, безлимитные, с заявленным балансом или неизвестной формы —
/// отказ: такой снимок upstream сам трактует как путь восстановления.
fn check_credits(snapshot: &serde_json::Map<String, Value>) -> Result<(), Rejection> {
    let credits = match snapshot.get("credits") {
        None | Some(Value::Null) => return Ok(()),
        Some(credits) => object(credits)?,
    };
    let flag = |key: &str| -> Result<bool, Rejection> {
        match credits.get(key) {
            Some(Value::Bool(flag)) => Ok(*flag),
            _ => Err(Rejection::MalformedMetadata),
        }
    };
    if flag("hasCredits")? || flag("unlimited")? {
        return Err(Rejection::CreditsPresent);
    }
    match credits.get("balance") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(balance)) if balance.trim().is_empty() => {
            Err(Rejection::MalformedMetadata)
        }
        Some(Value::String(_)) => Err(Rejection::CreditsPresent),
        Some(_) => Err(Rejection::MalformedMetadata),
    }
}

/// Окно по схеме v2: usedPercent — целое i32 не ниже нуля (свыше 100 бывает),
/// длительность и сброс — целые или null.
fn check_window(window: &serde_json::Map<String, Value>) -> Result<(), Rejection> {
    match window.get("usedPercent") {
        Some(Value::Number(used))
            if used
                .as_i64()
                .is_some_and(|value| (0..=i64::from(i32::MAX)).contains(&value)) => {}
        _ => return Err(Rejection::MalformedMetadata),
    }
    for key in ["windowDurationMins", "resetsAt"] {
        match window.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::Number(value)) if value.as_i64().is_some() => {}
            _ => return Err(Rejection::MalformedMetadata),
        }
    }
    Ok(())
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
            "primary": {"usedPercent": 42, "windowDurationMins": 300, "resetsAt": 2_000_000_000},
            "secondary": {"usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 2_000_000_000},
            "credits": {"hasCredits": false, "unlimited": false, "balance": null},
            "spendControlReached": false,
            "rateLimitReachedType": null
        });
        json!({
            "ordinaryUsageAllowed": true,
            "accountId": "synthetic-account",
            "rateLimitUpsell": null,
            // Сбросы лимитов — не деньги: значение здесь не должно влиять на итог.
            "rateLimitResetCredits": {"availableCount": 3, "credits": null},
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
        rate_limits_thread_id: Option<&'static str>,
        supports_luna_reserve: bool,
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
            rate_limits_thread_id: Some("synthetic-thread"),
            supports_luna_reserve: false,
        }
    }

    fn set_both_snapshots(fixture: &mut Fixture, key: &str, value: Value) {
        fixture.rate_limits_read["rateLimits"][key] = value.clone();
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"][key] = value;
    }

    fn set_both_credits(fixture: &mut Fixture, key: &str, value: Value) {
        fixture.rate_limits_read["rateLimits"]["credits"][key] = value.clone();
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["credits"][key] = value;
    }

    fn check(fixture: &Fixture) -> OrdinaryUsageObservation {
        ordinary_usage_observation(&Metadata {
            trusted_cli_version: fixture.trusted_cli_version,
            limits_observed_at_ms: fixture.limits_observed_at_ms,
            checked_at_ms: fixture.checked_at_ms,
            account_read: &fixture.account_read,
            config_read: &fixture.config_read,
            rate_limits_read: &fixture.rate_limits_read,
            thread: &fixture.thread,
            rate_limits_thread_id: fixture.rate_limits_thread_id,
            supports_luna_reserve: fixture.supports_luna_reserve,
        })
    }

    fn observed(fixture: &Fixture) {
        assert_eq!(check(fixture), OrdinaryUsageObservation::Observed);
    }

    fn rejected(fixture: &Fixture, expected: Rejection) {
        assert_eq!(check(fixture), OrdinaryUsageObservation::Rejected(expected));
    }

    #[test]
    fn a_documented_ordinary_usage_fixture_is_observed() {
        let mut fixture = base_fixture();
        // `cliVersion` треда не доказательство: чужая запись в thread не мешает,
        // а отсутствие `model_provider` в слоях конфига — штатный путь
        // (встроенный поставщик применяется при загрузке).
        fixture.thread["cliVersion"] = json!("0.0.0");
        fixture.config_read["config"]
            .as_object_mut()
            .unwrap()
            .remove("model_provider");
        observed(&fixture);
        // Явный официальный конечный пункт поверх умолчания маршрут не меняет.
        fixture.config_read["config"]["openai_base_url"] =
            json!("https://chatgpt.com/backend-api/codex");
        fixture.config_read["config"]["chatgpt_base_url"] =
            json!("https://chatgpt.com/backend-api/");
        observed(&fixture);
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
    fn luna_reserve_and_wrong_thread_scoped_reads_are_rejected() {
        let mut fixture = base_fixture();
        fixture.supports_luna_reserve = true;
        rejected(&fixture, Rejection::LunaReserveUnsupported);
        let mut fixture = base_fixture();
        fixture.rate_limits_thread_id = None;
        rejected(&fixture, Rejection::ThreadBindingMismatch);
        let mut fixture = base_fixture();
        fixture.rate_limits_thread_id = Some("another-thread");
        rejected(&fixture, Rejection::ThreadBindingMismatch);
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
            // На этой границе тарифы вне consumer-подписки не доказаны.
            ("business", Rejection::UnknownPlan),
            ("enterprise", Rejection::UnknownPlan),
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
        set_both_snapshots(&mut fixture, "planType", json!("team"));
        rejected(&fixture, Rejection::PlanMismatch);
    }

    #[test]
    fn missing_user_or_openai_auth_requirement_is_rejected() {
        let mut fixture = base_fixture();
        fixture.account_read["userId"] = json!(null);
        rejected(&fixture, Rejection::MissingUserId);
        let mut fixture = base_fixture();
        fixture.account_read["userId"] = json!("  ");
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
        // Государственный контур ordinaryUsageAllowed=true не выдаёт upstream.
        let mut fixture = base_fixture();
        fixture.account_read["workspaceRouting"]["backendOrigin"] =
            json!("https://gov.chatgpt.com");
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
    fn any_reached_type_credits_or_spend_control_blocks_the_observation() {
        for reached in [
            "rate_limit_reached",
            "workspace_owner_credits_depleted",
            "workspace_member_usage_limit_reached",
        ] {
            let mut fixture = base_fixture();
            set_both_snapshots(&mut fixture, "rateLimitReachedType", json!(reached));
            rejected(&fixture, Rejection::RateLimitReached);
        }
        let mut fixture = base_fixture();
        set_both_credits(&mut fixture, "hasCredits", json!(true));
        rejected(&fixture, Rejection::CreditsPresent);
        let mut fixture = base_fixture();
        set_both_credits(&mut fixture, "unlimited", json!(true));
        rejected(&fixture, Rejection::CreditsPresent);
        // Заявленный баланс при hasCredits=false — противоречие формы снимка.
        let mut fixture = base_fixture();
        set_both_credits(&mut fixture, "balance", json!("12.50"));
        rejected(&fixture, Rejection::CreditsPresent);
        let mut fixture = base_fixture();
        set_both_snapshots(&mut fixture, "spendControlReached", json!(true));
        rejected(&fixture, Rejection::SpendControlReached);
        let mut fixture = base_fixture();
        set_both_snapshots(&mut fixture, "limitId", json!("other"));
        rejected(&fixture, Rejection::NonCodexLimit);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimits"]
            .as_object_mut()
            .unwrap()
            .remove("limitId");
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]
            .as_object_mut()
            .unwrap()
            .remove("limitId");
        rejected(&fixture, Rejection::NonCodexLimit);
    }

    #[test]
    fn an_upsell_banner_blocks_even_with_a_positive_ordinary_flag() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimitUpsell"] = json!({"bannerType": "recovery"});
        rejected(&fixture, Rejection::UpsellPresent);
    }

    #[test]
    fn contradictory_mirrors_and_missing_by_id_snapshot_are_rejected() {
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["primary"]["usedPercent"] =
            json!(43);
        rejected(&fixture, Rejection::MirrorsContradictory);
        let mut fixture = base_fixture();
        fixture.rate_limits_read["rateLimitsByLimitId"] = json!({"other": {}});
        rejected(&fixture, Rejection::MissingRateLimits);
        let mut fixture = base_fixture();
        fixture
            .rate_limits_read
            .as_object_mut()
            .unwrap()
            .remove("rateLimitsByLimitId");
        rejected(&fixture, Rejection::MissingRateLimits);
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
        // usedPercent по схеме v2 — целое i32: дробь и отрицательное значение невалидны.
        for used in [json!(42.5), json!(-1), json!("42")] {
            let mut fixture = base_fixture();
            fixture.rate_limits_read["rateLimits"]["primary"]["usedPercent"] = used.clone();
            fixture.rate_limits_read["rateLimitsByLimitId"]["codex"]["primary"]["usedPercent"] =
                used;
            rejected(&fixture, Rejection::MalformedMetadata);
        }
        // Снимок кредитов без обязательных флагов — невалидная форма.
        let mut fixture = base_fixture();
        set_both_credits(&mut fixture, "hasCredits", json!(null));
        rejected(&fixture, Rejection::MalformedMetadata);
    }
}
