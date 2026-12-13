//! Предикат допуска подсказки следующего сообщения по биллингу и квоте.
//!
//! Этот модуль ничего не запускает, не списывает и не меняет: он только отвечает,
//! можно ли доверенному вызывающему делать один запрос подсказки в доказанном
//! подписочном или нулевом режиме. Никакого RPC, зарядки, UI и миграций здесь нет.
//!
//! Контракт вызывающего (обязателен, модуль его не проверяет): вызывающий держит
//! блокировки учётной записи и очереди, сам проверяет владельца, точное соединение,
//! живой процесс, подтверждённую модель, прямое происхождение хода, согласие
//! владельца на этот харнесс, отсутствие удержаний и ошибок, а также долговечное
//! одноразовое разрешение. Сюда передаются только уже сверённые ожидаемые харнесс
//! и модель, машина, действительная учётная запись и точное наблюдение из доверенного
//! процесса; пользовательских флагов и секретов в inputs нет.
//!
//! Право не выводится из имени провайдера, освобождения от лимитов, псевдонима или
//! суффикса `-free`. Поддерживаются только: Pi `openai-codex/*` и Codex ChatGPT с
//! явным совпадающим доказательством подписки Codex; OpenCode `opencode-go/*` с
//! доказательством Go (не `opencode/*` Zen); нулевая модель вне подписки — только со
//! свежей проверенной нулевой ценой по каждой значимой категории и без запасного
//! платного пути. Все прочие пути отклоняются с типизированным отказом.
//!
//! Коды отказов (`Refusal::code`): `missing_machine`, `missing_proof`,
//! `unknown_endpoint`, `endpoint_basis_mismatch`, `missing_account_identity`,
//! `cross_account`, `paid_api_possible`, `paid_overage_possible`, `future_proof`,
//! `stale_proof`, `missing_proof_expiry`, `expired_proof`, `contradictory_proof`,
//! `wrong_model`, `unsupported_path`, `unsupported_provider`, `missing_quota_row`,
//! `quota_provider_mismatch`, `missing_window`, `estimated_window`, `future_window`,
//! `stale_window`, `missing_window_expiry`, `expired_window`, `contradictory_window`,
//! `remaining_below_threshold`, `weekly_owner_reserve`, `weekly_reserve_active`,
//! `free_tier_exhausted`, `future_zero_charge`, `stale_zero_charge`,
//! `expired_zero_charge`, `missing_charge_tier`, `nonzero_charge_tier`,
//! `invalid_charge_tier`, `zero_fallback_unproven`.

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::config::LimitsConfig;
use crate::limit_settings::LimitSettings;
use crate::limits::{DataConfidence, Window};
use crate::suggestion_consent::Harness as SuggestionHarness;

/// Какая конечная точка фактически обслуживает запрос по наблюдению доверенного процесса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// Известная подписочная конечная точка.
    Subscription,
    /// Известная конечная точка нулевой модели.
    ZeroPriced,
    /// Внешняя или неидентифицированная конечная точка.
    Unknown,
}

/// Может ли путь оказаться платным API-запросом.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidRisk {
    /// Платный API доказанно исключён наблюдением процесса.
    Excluded,
    /// Платный API возможен.
    Possible,
    /// Исключение не доказано.
    Unknown,
}

/// Может ли исчерпание подписки уйти в платную доплату.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidOverageRisk {
    /// Платная доплата доказанно исключена наблюдением процесса.
    Excluded,
    /// Платная доплата возможна.
    Possible,
    /// Исключение не доказано.
    Unknown,
}

/// Категории цены, по которым нулевая модель обязана доказать ноль.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeTier {
    Input,
    Output,
    CacheRead,
    CacheWrite,
}

impl ChargeTier {
    pub const ALL: [ChargeTier; 4] = [
        ChargeTier::Input,
        ChargeTier::Output,
        ChargeTier::CacheRead,
        ChargeTier::CacheWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ChargeTier::Input => "input",
            ChargeTier::Output => "output",
            ChargeTier::CacheRead => "cache_read",
            ChargeTier::CacheWrite => "cache_write",
        }
    }
}

/// Есть ли у нулевой модели запасной платный путь.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackKind {
    /// Запасного пути нет и это подтверждено наблюдением.
    ConfirmedNone,
    /// Запасной платный путь возможен.
    PossiblePaid,
    /// Отсутствие запасного пути не доказано.
    Unknown,
}

/// Свежая проверка нулевой цены по всем значимым категориям.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZeroChargeEvidence {
    pub verified_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// Цена за миллион входных токенов в минорных единицах; `None` — категория не проверена.
    pub input_per_million: Option<i64>,
    pub output_per_million: Option<i64>,
    pub cache_read_per_million: Option<i64>,
    pub cache_write_per_million: Option<i64>,
    pub fallback: FallbackKind,
}

/// Чем доказан бесплатный для владельца режим запроса.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BillingBasis {
    /// Доказанная подписка реестра: `codex` (ChatGPT) или `opencode` (Go).
    Subscription { provider: &'static str },
    /// Проверенная нулевая цена вне подписки.
    ZeroPriced(ZeroChargeEvidence),
}

/// Точное наблюдение биллинга из доверенного процесса.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedProof {
    /// Учётная запись, названная процессом из данных входа провайдера.
    pub account: String,
    pub observed_at: DateTime<Utc>,
    /// Срок действия наблюдения; без него доказательство не работает.
    pub expires_at: Option<DateTime<Utc>>,
    pub endpoint: EndpointKind,
    pub paid_api: PaidRisk,
    pub paid_overage: PaidOverageRisk,
    pub basis: BillingBasis,
}

/// Одно окно квоты в пермилле расхода.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowReading {
    pub used_permille: u16,
    pub observed_at: DateTime<Utc>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// Состояние квоты одной пары (провайдер, учётная запись) из хранилища хаба.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaState {
    pub provider: String,
    pub account: String,
    pub data_confidence: DataConfidence,
    pub five_hour: Option<WindowReading>,
    pub weekly: Option<WindowReading>,
    pub monthly: Option<WindowReading>,
    /// Подтверждённое отсутствие пятичасового окна у провайдера.
    pub five_hour_absent_at: Option<DateTime<Utc>>,
    pub weekly_reserve_active: bool,
}

/// Действующие пороги владельца в том виде, который нужен предикату.
/// Берутся из `limit_settings::effective`; здесь умолчаний конфигурации как
/// тождества учётной записи не выдумывается.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionSettings {
    pub danger_remaining_pct: u16,
    pub reserve_remaining_pct: u16,
}

impl From<LimitSettings> for AdmissionSettings {
    fn from(settings: LimitSettings) -> Self {
        Self {
            danger_remaining_pct: settings.danger_remaining_pct,
            reserve_remaining_pct: settings.reserve_remaining_pct,
        }
    }
}

/// Вход чистого предиката. Все проверки владельца, процесса, модели, согласия,
/// удержаний и одноразового разрешения уже сделал вызывающий под своими замками.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionInput<'a> {
    pub harness: SuggestionHarness,
    /// Подтверждённая модель хода; вызывающий сверил её с фактическим процессом.
    pub model: &'a str,
    pub machine_id: Uuid,
    /// Действительная учётная запись, выведенная вызывающим под замками явной строкой,
    /// а не умолчанием конфигурации.
    pub effective_account: &'a str,
    pub proof: Option<&'a ObservedProof>,
    /// Состояние квоты той же строки; `None` — строки пары в хранилище нет.
    pub quota: Option<&'a QuotaState>,
    pub settings: AdmissionSettings,
    /// Вычислено вызывающим из `free_tier::active_in_tx` для этой машины и модели.
    pub free_tier_exhausted: bool,
    pub now: DateTime<Utc>,
    /// Граница свежести (текущая политика `LimitsConfig::stale_after`).
    pub fresh_for: std::time::Duration,
}

/// Вход транзакционного помощника: квоту, пороги и исчерпание бесплатного уровня
/// помощник читает сам из базы на том же соединении.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRequest<'a> {
    pub harness: SuggestionHarness,
    pub model: &'a str,
    pub machine_id: Uuid,
    pub effective_account: &'a str,
    pub proof: Option<&'a ObservedProof>,
    pub now: DateTime<Utc>,
}

/// Пропущенный в запрос режим после всех проверок.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmittedBasis {
    Subscription { provider: &'static str },
    ZeroPriced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub basis: AdmittedBasis,
    pub account: String,
}

/// Типизированный отказ с устойчивым машинным кодом. Тексты ошибок — английские;
/// данные владельца и секреты в них не попадают.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("missing_machine")]
    MissingMachine,
    #[error("missing_proof")]
    MissingProof,
    #[error("unknown_endpoint")]
    UnknownEndpoint,
    #[error("endpoint_basis_mismatch")]
    EndpointBasisMismatch,
    #[error("missing_account_identity")]
    MissingAccountIdentity,
    #[error("cross_account")]
    CrossAccount,
    #[error("paid_api_possible")]
    PaidApiNotExcluded,
    #[error("paid_overage_possible")]
    PaidOverageNotExcluded,
    #[error("future_proof")]
    FutureProof,
    #[error("stale_proof")]
    StaleProof,
    #[error("missing_proof_expiry")]
    MissingProofExpiry,
    #[error("expired_proof")]
    ExpiredProof,
    #[error("contradictory_proof")]
    ContradictoryProof,
    #[error("wrong_model")]
    WrongModel,
    #[error("unsupported_path")]
    UnsupportedPath,
    #[error("unsupported_provider")]
    UnsupportedProvider,
    #[error("missing_quota_row")]
    MissingQuotaRow,
    #[error("quota_provider_mismatch")]
    ProviderMismatch,
    #[error("missing_window")]
    MissingWindow { window: Window },
    #[error("estimated_window")]
    EstimatedWindow { window: Window },
    #[error("future_window")]
    FutureWindow { window: Window },
    #[error("stale_window")]
    StaleWindow { window: Window },
    #[error("missing_window_expiry")]
    MissingWindowExpiry { window: Window },
    #[error("expired_window")]
    ExpiredWindow { window: Window },
    #[error("contradictory_window")]
    ContradictoryWindow { window: Window },
    #[error("remaining_below_threshold")]
    BelowThreshold { window: Window },
    #[error("weekly_owner_reserve")]
    WeeklyOwnerReserve,
    #[error("weekly_reserve_active")]
    WeeklyReserveActive,
    #[error("free_tier_exhausted")]
    FreeTierExhausted,
    #[error("future_zero_charge")]
    FutureZeroCharge,
    #[error("stale_zero_charge")]
    StaleZeroCharge,
    #[error("expired_zero_charge")]
    ExpiredZeroCharge,
    #[error("missing_charge_tier")]
    MissingChargeTier { tier: ChargeTier },
    #[error("nonzero_charge_tier")]
    NonZeroChargeTier { tier: ChargeTier },
    #[error("invalid_charge_tier")]
    InvalidChargeTier { tier: ChargeTier },
    #[error("zero_fallback_unproven")]
    ZeroFallbackUnproven,
}

impl Refusal {
    /// Устойчивый snake_case код отказа для последующей проводки.
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::MissingMachine => "missing_machine",
            Refusal::MissingProof => "missing_proof",
            Refusal::UnknownEndpoint => "unknown_endpoint",
            Refusal::EndpointBasisMismatch => "endpoint_basis_mismatch",
            Refusal::MissingAccountIdentity => "missing_account_identity",
            Refusal::CrossAccount => "cross_account",
            Refusal::PaidApiNotExcluded => "paid_api_possible",
            Refusal::PaidOverageNotExcluded => "paid_overage_possible",
            Refusal::FutureProof => "future_proof",
            Refusal::StaleProof => "stale_proof",
            Refusal::MissingProofExpiry => "missing_proof_expiry",
            Refusal::ExpiredProof => "expired_proof",
            Refusal::ContradictoryProof => "contradictory_proof",
            Refusal::WrongModel => "wrong_model",
            Refusal::UnsupportedPath => "unsupported_path",
            Refusal::UnsupportedProvider => "unsupported_provider",
            Refusal::MissingQuotaRow => "missing_quota_row",
            Refusal::ProviderMismatch => "quota_provider_mismatch",
            Refusal::MissingWindow { .. } => "missing_window",
            Refusal::EstimatedWindow { .. } => "estimated_window",
            Refusal::FutureWindow { .. } => "future_window",
            Refusal::StaleWindow { .. } => "stale_window",
            Refusal::MissingWindowExpiry { .. } => "missing_window_expiry",
            Refusal::ExpiredWindow { .. } => "expired_window",
            Refusal::ContradictoryWindow { .. } => "contradictory_window",
            Refusal::BelowThreshold { .. } => "remaining_below_threshold",
            Refusal::WeeklyOwnerReserve => "weekly_owner_reserve",
            Refusal::WeeklyReserveActive => "weekly_reserve_active",
            Refusal::FreeTierExhausted => "free_tier_exhausted",
            Refusal::FutureZeroCharge => "future_zero_charge",
            Refusal::StaleZeroCharge => "stale_zero_charge",
            Refusal::ExpiredZeroCharge => "expired_zero_charge",
            Refusal::MissingChargeTier { .. } => "missing_charge_tier",
            Refusal::NonZeroChargeTier { .. } => "nonzero_charge_tier",
            Refusal::InvalidChargeTier { .. } => "invalid_charge_tier",
            Refusal::ZeroFallbackUnproven => "zero_fallback_unproven",
        }
    }
}

/// Ошибка транзакционной проводки: отказ предиката или ошибка базы.
#[derive(Debug, thiserror::Error)]
pub enum AdmissionError {
    #[error(transparent)]
    Refusal(#[from] Refusal),
    #[error("db_error")]
    Db(#[from] sqlx::Error),
}

fn fresh_window(fresh_for: std::time::Duration) -> chrono::TimeDelta {
    chrono::TimeDelta::from_std(fresh_for).unwrap_or(chrono::TimeDelta::MAX)
}

fn check_reading(
    reading: &WindowReading,
    window: Window,
    quota: &QuotaState,
    settings: AdmissionSettings,
    now: DateTime<Utc>,
    fresh_for: std::time::Duration,
) -> Result<(), Refusal> {
    if reading.used_permille > 1000 {
        return Err(Refusal::ContradictoryWindow { window });
    }
    if quota.data_confidence == DataConfidence::Estimated {
        return Err(Refusal::EstimatedWindow { window });
    }
    if reading.observed_at > now {
        return Err(Refusal::FutureWindow { window });
    }
    if now - reading.observed_at > fresh_window(fresh_for) {
        return Err(Refusal::StaleWindow { window });
    }
    let Some(resets_at) = reading.resets_at else {
        return Err(Refusal::MissingWindowExpiry { window });
    };
    if resets_at <= now {
        return Err(Refusal::ExpiredWindow { window });
    }
    if resets_at <= reading.observed_at {
        return Err(Refusal::ContradictoryWindow { window });
    }
    // Остаток в промилле детерминированно: равенство порогу — отказ, ниже только 5% минимум.
    let remaining = 1000 - i32::from(reading.used_permille);
    let threshold = (i32::from(settings.danger_remaining_pct) * 10).max(50);
    if remaining <= threshold {
        return Err(Refusal::BelowThreshold { window });
    }
    if window == Window::Weekly
        && settings.reserve_remaining_pct > 0
        && remaining <= i32::from(settings.reserve_remaining_pct) * 10
    {
        return Err(Refusal::WeeklyOwnerReserve);
    }
    Ok(())
}

fn check_charge_tier(value: Option<i64>, tier: ChargeTier) -> Result<(), Refusal> {
    match value {
        None => Err(Refusal::MissingChargeTier { tier }),
        Some(0) => Ok(()),
        Some(v) if v > 0 => Err(Refusal::NonZeroChargeTier { tier }),
        Some(_) => Err(Refusal::InvalidChargeTier { tier }),
    }
}

/// Чистый предикат: детерминированная проверка доказательства и квоты.
pub fn evaluate(input: &AdmissionInput<'_>) -> Result<Admission, Refusal> {
    if input.machine_id == Uuid::nil() {
        return Err(Refusal::MissingMachine);
    }
    if !canterlot_proto::limits::valid_account(input.effective_account) {
        return Err(Refusal::MissingAccountIdentity);
    }
    let Some(proof) = input.proof else {
        return Err(Refusal::MissingProof);
    };
    if !canterlot_proto::limits::valid_account(&proof.account) {
        return Err(Refusal::MissingAccountIdentity);
    }
    if proof.account != input.effective_account {
        return Err(Refusal::CrossAccount);
    }
    if proof.endpoint == EndpointKind::Unknown {
        return Err(Refusal::UnknownEndpoint);
    }
    if proof.paid_api != PaidRisk::Excluded {
        return Err(Refusal::PaidApiNotExcluded);
    }
    if proof.paid_overage != PaidOverageRisk::Excluded {
        return Err(Refusal::PaidOverageNotExcluded);
    }
    let now = input.now;
    if proof.observed_at > now {
        return Err(Refusal::FutureProof);
    }
    if now - proof.observed_at > fresh_window(input.fresh_for) {
        return Err(Refusal::StaleProof);
    }
    let Some(proof_expires) = proof.expires_at else {
        return Err(Refusal::MissingProofExpiry);
    };
    if proof_expires <= now {
        return Err(Refusal::ExpiredProof);
    }
    if proof_expires <= proof.observed_at {
        return Err(Refusal::ContradictoryProof);
    }
    if input.model.is_empty() {
        return Err(Refusal::WrongModel);
    }
    match &proof.basis {
        BillingBasis::Subscription { provider } => {
            if proof.endpoint != EndpointKind::Subscription {
                return Err(Refusal::EndpointBasisMismatch);
            }
            let Some(subscription) = crate::subscription_registry::by_id(provider) else {
                return Err(Refusal::UnsupportedProvider);
            };
            if *provider != "codex" && *provider != "opencode" {
                return Err(Refusal::UnsupportedProvider);
            }
            match *provider {
                "codex" => match input.harness {
                    SuggestionHarness::Codex => {}
                    SuggestionHarness::Pi => {
                        input
                            .model
                            .strip_prefix("openai-codex/")
                            .filter(|rest| !rest.is_empty())
                            .ok_or(Refusal::WrongModel)?;
                    }
                    SuggestionHarness::Opencode => return Err(Refusal::UnsupportedPath),
                },
                _ => match input.harness {
                    SuggestionHarness::Opencode => {
                        input
                            .model
                            .strip_prefix("opencode-go/")
                            .filter(|rest| !rest.is_empty())
                            .ok_or(Refusal::WrongModel)?;
                    }
                    _ => return Err(Refusal::UnsupportedPath),
                },
            }
            let Some(quota) = input.quota else {
                return Err(Refusal::MissingQuotaRow);
            };
            if quota.provider != *provider {
                return Err(Refusal::ProviderMismatch);
            }
            if !canterlot_proto::limits::valid_account(&quota.account) {
                return Err(Refusal::MissingAccountIdentity);
            }
            if quota.account != input.effective_account {
                return Err(Refusal::CrossAccount);
            }
            if quota.weekly_reserve_active {
                return Err(Refusal::WeeklyReserveActive);
            }
            if input.free_tier_exhausted {
                return Err(Refusal::FreeTierExhausted);
            }
            for window in subscription.windows.iter().copied() {
                let reading = match window {
                    Window::FiveHour => quota.five_hour.as_ref(),
                    Window::Weekly => quota.weekly.as_ref(),
                    Window::Monthly => quota.monthly.as_ref(),
                    Window::WeeklyFable => None,
                };
                let reading = if window == Window::FiveHour {
                    match (reading, quota.five_hour_absent_at) {
                        (Some(_), Some(_)) => {
                            return Err(Refusal::ContradictoryWindow { window });
                        }
                        (None, Some(absent_at)) => {
                            // Подтверждённое отсутствие пятичасового окна разрешено только Codex.
                            if *provider != "codex" {
                                return Err(Refusal::MissingWindow { window });
                            }
                            if quota.data_confidence == DataConfidence::Estimated {
                                return Err(Refusal::EstimatedWindow { window });
                            }
                            if absent_at > now {
                                return Err(Refusal::FutureWindow { window });
                            }
                            if now - absent_at > fresh_window(input.fresh_for) {
                                return Err(Refusal::StaleWindow { window });
                            }
                            continue;
                        }
                        (None, None) => return Err(Refusal::MissingWindow { window }),
                        (Some(reading), None) => reading,
                    }
                } else {
                    let Some(reading) = reading else {
                        return Err(Refusal::MissingWindow { window });
                    };
                    reading
                };
                check_reading(reading, window, quota, input.settings, now, input.fresh_for)?;
            }
            Ok(Admission {
                basis: AdmittedBasis::Subscription { provider },
                account: input.effective_account.to_owned(),
            })
        }
        BillingBasis::ZeroPriced(evidence) => {
            if proof.endpoint != EndpointKind::ZeroPriced {
                return Err(Refusal::EndpointBasisMismatch);
            }
            if input.free_tier_exhausted {
                return Err(Refusal::FreeTierExhausted);
            }
            if evidence.verified_at > now {
                return Err(Refusal::FutureZeroCharge);
            }
            if now - evidence.verified_at > fresh_window(input.fresh_for) {
                return Err(Refusal::StaleZeroCharge);
            }
            if evidence.expires_at <= now {
                return Err(Refusal::ExpiredZeroCharge);
            }
            if evidence.expires_at <= evidence.verified_at {
                return Err(Refusal::ContradictoryProof);
            }
            check_charge_tier(evidence.input_per_million, ChargeTier::Input)?;
            check_charge_tier(evidence.output_per_million, ChargeTier::Output)?;
            check_charge_tier(evidence.cache_read_per_million, ChargeTier::CacheRead)?;
            check_charge_tier(evidence.cache_write_per_million, ChargeTier::CacheWrite)?;
            if evidence.fallback != FallbackKind::ConfirmedNone {
                return Err(Refusal::ZeroFallbackUnproven);
            }
            Ok(Admission {
                basis: AdmittedBasis::ZeroPriced,
                account: input.effective_account.to_owned(),
            })
        }
    }
}

fn stored_reading(
    used: Option<i32>,
    observed_at: Option<DateTime<Utc>>,
    resets_at: Option<DateTime<Utc>>,
) -> Option<WindowReading> {
    let observed_at = observed_at?;
    let used = used?;
    Some(WindowReading {
        // Вне диапазона базы — заведомо противоречивое значение, предикат откажет.
        used_permille: u16::try_from(used).unwrap_or(u16::MAX),
        observed_at,
        resets_at,
    })
}

/// Минимальный помощник чтения на соединении вызывающего.
///
/// Читает фактическую строку `provider_limits` по точной паре провайдер/учётная
/// запись, действующие пороги владельца и исчерпания бесплатного уровня машины,
/// затем зовёт чистый предикат. Строку не создаёт и не блокирует: отсутствие строки —
/// отказ, а не повод подставить другую учётную запись или умолчание конфигурации.
/// Замки учётной записи и очереди держит вызывающий.
pub async fn admit_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    config: &LimitsConfig,
    request: TxRequest<'_>,
) -> Result<Admission, AdmissionError> {
    let settings: AdmissionSettings = crate::limit_settings::effective(conn, owner_id, config)
        .await?
        .into();
    let exhausted = crate::free_tier::active_in_tx(conn, request.machine_id, request.now).await?;
    let free_tier_exhausted = exhausted
        .iter()
        .any(|row| row.covers(request.harness.as_str(), request.model, None));
    let quota_state: Option<QuotaState> = match request.proof.map(|proof| &proof.basis) {
        Some(BillingBasis::Subscription { provider }) => {
            type StoredRow = (
                String,
                String,
                Option<i32>,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
                Option<i32>,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
                Option<i32>,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
                Option<DateTime<Utc>>,
                bool,
                Option<String>,
            );
            let row: Option<StoredRow> = sqlx::query_as(
                "select provider, account,
                        five_hour_used_permille, five_hour_resets_at, five_hour_observed_at,
                        weekly_used_permille, weekly_resets_at, weekly_observed_at,
                        monthly_used_permille, monthly_resets_at, monthly_observed_at,
                        five_hour_absent_at, weekly_reserve_active, data_confidence
                   from provider_limits where provider = $1 and account = $2",
            )
            .bind(*provider)
            .bind(request.effective_account)
            .fetch_optional(&mut *conn)
            .await?;
            row.map(
                |(
                    provider,
                    account,
                    fh_used,
                    fh_resets,
                    fh_observed,
                    wk_used,
                    wk_resets,
                    wk_observed,
                    mo_used,
                    mo_resets,
                    mo_observed,
                    five_hour_absent_at,
                    weekly_reserve_active,
                    confidence,
                )| QuotaState {
                    provider,
                    account,
                    data_confidence: DataConfidence::from_stored(
                        confidence.as_deref().unwrap_or("exact"),
                    ),
                    five_hour: stored_reading(fh_used, fh_observed, fh_resets),
                    weekly: stored_reading(wk_used, wk_observed, wk_resets),
                    monthly: stored_reading(mo_used, mo_observed, mo_resets),
                    five_hour_absent_at,
                    weekly_reserve_active,
                },
            )
        }
        _ => None,
    };
    let input = AdmissionInput {
        harness: request.harness,
        model: request.model,
        machine_id: request.machine_id,
        effective_account: request.effective_account,
        proof: request.proof,
        quota: quota_state.as_ref(),
        settings,
        free_tier_exhausted,
        now: request.now,
        fresh_for: config.stale_after,
    };
    Ok(evaluate(&input)?)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 13, 12, 0, 0).unwrap()
    }

    fn fresh_for() -> std::time::Duration {
        std::time::Duration::from_secs(2100)
    }

    fn settings() -> AdmissionSettings {
        AdmissionSettings {
            danger_remaining_pct: 5,
            reserve_remaining_pct: 5,
        }
    }

    fn reading(used_permille: u16) -> WindowReading {
        WindowReading {
            used_permille,
            observed_at: now() - chrono::TimeDelta::seconds(60),
            resets_at: Some(now() + chrono::TimeDelta::hours(6)),
        }
    }

    fn quota(provider: &str) -> QuotaState {
        QuotaState {
            provider: provider.to_owned(),
            account: "owner".to_owned(),
            data_confidence: DataConfidence::Exact,
            five_hour: Some(reading(100)),
            weekly: Some(reading(200)),
            monthly: Some(reading(300)),
            five_hour_absent_at: None,
            weekly_reserve_active: false,
        }
    }

    fn subscription_proof(provider: &'static str) -> ObservedProof {
        ObservedProof {
            account: "owner".to_owned(),
            observed_at: now() - chrono::TimeDelta::seconds(60),
            expires_at: Some(now() + chrono::TimeDelta::hours(1)),
            endpoint: EndpointKind::Subscription,
            paid_api: PaidRisk::Excluded,
            paid_overage: PaidOverageRisk::Excluded,
            basis: BillingBasis::Subscription { provider },
        }
    }

    fn zero_evidence() -> ZeroChargeEvidence {
        ZeroChargeEvidence {
            verified_at: now() - chrono::TimeDelta::seconds(60),
            expires_at: now() + chrono::TimeDelta::hours(1),
            input_per_million: Some(0),
            output_per_million: Some(0),
            cache_read_per_million: Some(0),
            cache_write_per_million: Some(0),
            fallback: FallbackKind::ConfirmedNone,
        }
    }

    fn zero_proof() -> ObservedProof {
        ObservedProof {
            account: "owner".to_owned(),
            observed_at: now() - chrono::TimeDelta::seconds(60),
            expires_at: Some(now() + chrono::TimeDelta::hours(1)),
            endpoint: EndpointKind::ZeroPriced,
            paid_api: PaidRisk::Excluded,
            paid_overage: PaidOverageRisk::Excluded,
            basis: BillingBasis::ZeroPriced(zero_evidence()),
        }
    }

    fn codex_input<'a>(
        proof: &'a ObservedProof,
        quota: Option<&'a QuotaState>,
    ) -> AdmissionInput<'a> {
        AdmissionInput {
            harness: SuggestionHarness::Codex,
            model: "gpt-6.1-sol",
            machine_id: Uuid::from_u128(1),
            effective_account: "owner",
            proof: Some(proof),
            quota,
            settings: settings(),
            free_tier_exhausted: false,
            now: now(),
            fresh_for: fresh_for(),
        }
    }

    fn go_input<'a>(proof: &'a ObservedProof, quota: Option<&'a QuotaState>) -> AdmissionInput<'a> {
        let mut input = codex_input(proof, quota);
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash";
        input
    }

    fn assert_refusal(input: &AdmissionInput<'_>, expected: Refusal) {
        assert_eq!(evaluate(input), Err(expected));
    }

    #[test]
    fn codex_chatgpt_and_pi_openai_codex_succeed_only_with_matching_proof() {
        let proof = subscription_proof("codex");
        let state = quota("codex");
        let admitted = evaluate(&codex_input(&proof, Some(&state))).unwrap();
        assert_eq!(
            admitted.basis,
            AdmittedBasis::Subscription { provider: "codex" }
        );
        let mut pi = codex_input(&proof, Some(&state));
        pi.harness = SuggestionHarness::Pi;
        pi.model = "openai-codex/gpt-6.1-sol";
        assert!(evaluate(&pi).is_ok());
        // Отсутствие строки квоты — отказ, а не тихая подмена другой учётной записи.
        assert_refusal(&codex_input(&proof, None), Refusal::MissingQuotaRow);
    }

    #[test]
    fn go_succeeds_and_free_suffix_never_skips_go_quota() {
        let proof = subscription_proof("opencode");
        let state = quota("opencode");
        assert!(evaluate(&go_input(&proof, Some(&state))).is_ok());
        let mut free_labelled = go_input(&proof, Some(&state));
        free_labelled.model = "opencode-go/deepseek-v4.1-flash-free";
        assert!(evaluate(&free_labelled).is_ok());
        let mut exhausted = quota("opencode");
        exhausted.monthly = Some(reading(960));
        assert_refusal(
            &go_input(&proof, Some(&exhausted)),
            Refusal::BelowThreshold {
                window: Window::Monthly,
            },
        );
        // Модель Go с суффиксом при пустом месяце обязана отказать так же.
        let mut missing = quota("opencode");
        missing.monthly = None;
        let mut labelled = go_input(&proof, Some(&missing));
        labelled.model = "opencode-go/deepseek-v4.1-flash-free";
        assert_refusal(
            &labelled,
            Refusal::MissingWindow {
                window: Window::Monthly,
            },
        );
    }

    #[test]
    fn zero_priced_succeeds_without_subscription_quota_only_with_full_evidence() {
        let proof = zero_proof();
        let mut input = codex_input(&proof, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        let admitted = evaluate(&input).unwrap();
        assert_eq!(admitted.basis, AdmittedBasis::ZeroPriced);
        let mut nonzero = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut nonzero.basis {
            evidence.output_per_million = Some(1);
        }
        let mut input = codex_input(&nonzero, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        assert_refusal(
            &input,
            Refusal::NonZeroChargeTier {
                tier: ChargeTier::Output,
            },
        );
        let mut missing_tier = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut missing_tier.basis {
            evidence.cache_write_per_million = None;
        }
        let mut input = codex_input(&missing_tier, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        assert_refusal(
            &input,
            Refusal::MissingChargeTier {
                tier: ChargeTier::CacheWrite,
            },
        );
        let mut negative = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut negative.basis {
            evidence.input_per_million = Some(-1);
        }
        let mut input = codex_input(&negative, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        assert_refusal(
            &input,
            Refusal::InvalidChargeTier {
                tier: ChargeTier::Input,
            },
        );
        let mut fallback = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut fallback.basis {
            evidence.fallback = FallbackKind::Unknown;
        }
        let mut input = codex_input(&fallback, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        assert_refusal(&input, Refusal::ZeroFallbackUnproven);
        let mut stale = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut stale.basis {
            evidence.verified_at = now() - chrono::TimeDelta::seconds(2101);
        }
        let mut input = codex_input(&stale, None);
        input.harness = SuggestionHarness::Pi;
        input.model = "home-gemma/27b";
        assert_refusal(&input, Refusal::StaleZeroCharge);
    }

    #[test]
    fn zero_priced_must_not_bypass_allowlist_or_go_quota() {
        // RED: положительное нулевое доказательство не должно пропускать Zen.
        let proof = zero_proof();
        let mut zen = codex_input(&proof, None);
        zen.harness = SuggestionHarness::Opencode;
        zen.model = "opencode/some-zen-model-free";
        assert!(
            evaluate(&zen).is_err(),
            "Zen under zero basis must be refused"
        );
        // RED: Go-free без строки квоты Go проходить не должен.
        let mut go_free = codex_input(&proof, None);
        go_free.harness = SuggestionHarness::Opencode;
        go_free.model = "opencode-go/deepseek-v4.1-flash-free";
        assert!(
            evaluate(&go_free).is_err(),
            "Go-free without Go quota must be refused"
        );
        // RED: произвольная модель Codex/Pi при нулевом доказательстве недопустима.
        let mut arbitrary = codex_input(&proof, None);
        arbitrary.harness = SuggestionHarness::Codex;
        arbitrary.model = "gpt-6.1-sol";
        assert!(
            evaluate(&arbitrary).is_err(),
            "zero basis outside opencode-go/*-free must be refused"
        );
    }

    #[test]
    fn proof_denials_are_typed_and_fail_closed() {
        let proof = subscription_proof("codex");
        let state = quota("codex");
        let mut input = codex_input(&proof, Some(&state));
        input.proof = None;
        assert_refusal(&input, Refusal::MissingProof);

        let mut unknown_endpoint = subscription_proof("codex");
        unknown_endpoint.endpoint = EndpointKind::Unknown;
        assert_refusal(
            &codex_input(&unknown_endpoint, Some(&state)),
            Refusal::UnknownEndpoint,
        );

        let mut mismatch = subscription_proof("codex");
        mismatch.endpoint = EndpointKind::ZeroPriced;
        assert_refusal(
            &codex_input(&mismatch, Some(&state)),
            Refusal::EndpointBasisMismatch,
        );

        let mut paid_api = subscription_proof("codex");
        paid_api.paid_api = PaidRisk::Unknown;
        assert_refusal(
            &codex_input(&paid_api, Some(&state)),
            Refusal::PaidApiNotExcluded,
        );

        let mut overage = subscription_proof("codex");
        overage.paid_overage = PaidOverageRisk::Possible;
        assert_refusal(
            &codex_input(&overage, Some(&state)),
            Refusal::PaidOverageNotExcluded,
        );

        let mut cross = subscription_proof("codex");
        cross.account = "other-account".to_owned();
        assert_refusal(&codex_input(&cross, Some(&state)), Refusal::CrossAccount);

        let mut no_identity = subscription_proof("codex");
        no_identity.account = String::new();
        assert_refusal(
            &codex_input(&no_identity, Some(&state)),
            Refusal::MissingAccountIdentity,
        );

        let mut future = subscription_proof("codex");
        future.observed_at = now() + chrono::TimeDelta::seconds(1);
        assert_refusal(&codex_input(&future, Some(&state)), Refusal::FutureProof);

        let mut stale = subscription_proof("codex");
        stale.observed_at = now() - chrono::TimeDelta::seconds(2101);
        assert_refusal(&codex_input(&stale, Some(&state)), Refusal::StaleProof);

        let mut no_expiry = subscription_proof("codex");
        no_expiry.expires_at = None;
        assert_refusal(
            &codex_input(&no_expiry, Some(&state)),
            Refusal::MissingProofExpiry,
        );

        let mut expired = subscription_proof("codex");
        expired.expires_at = Some(now());
        assert_refusal(&codex_input(&expired, Some(&state)), Refusal::ExpiredProof);
    }

    #[test]
    fn wrong_model_and_unsupported_paths_are_refused_without_inference() {
        let codex_proof = subscription_proof("codex");
        let codex_state = quota("codex");
        // Pi без точного префикса подписочного провайдера.
        let mut pi_wrong = codex_input(&codex_proof, Some(&codex_state));
        pi_wrong.harness = SuggestionHarness::Pi;
        pi_wrong.model = "kimi-coding/k3";
        assert_refusal(&pi_wrong, Refusal::WrongModel);
        let mut pi_empty = codex_input(&codex_proof, Some(&codex_state));
        pi_empty.harness = SuggestionHarness::Pi;
        pi_empty.model = "openai-codex/";
        assert_refusal(&pi_empty, Refusal::WrongModel);
        // OpenCode с подпиской Codex — неподдерживаемый путь, а не вывод по префиксу.
        let mut oc_wrong = codex_input(&codex_proof, Some(&codex_state));
        oc_wrong.harness = SuggestionHarness::Opencode;
        oc_wrong.model = "opencode-go/deepseek-v4.1-flash";
        assert_refusal(&oc_wrong, Refusal::UnsupportedPath);

        let go_proof = subscription_proof("opencode");
        let go_state = quota("opencode");
        // Zen `opencode/*` — не Go, даже если доказательство названо подпиской Go.
        let mut zen = go_input(&go_proof, Some(&go_state));
        zen.model = "opencode/some-zen-model";
        assert_refusal(&zen, Refusal::WrongModel);
        // Claude и Kimi из реестра сюда не допускаются вовсе.
        let mut claude_proof = subscription_proof("codex");
        claude_proof.basis = BillingBasis::Subscription { provider: "claude" };
        assert_refusal(
            &codex_input(&claude_proof, Some(&codex_state)),
            Refusal::UnsupportedProvider,
        );
        let mut unknown_proof = subscription_proof("codex");
        unknown_proof.basis = BillingBasis::Subscription {
            provider: "unknown",
        };
        assert_refusal(
            &codex_input(&unknown_proof, Some(&codex_state)),
            Refusal::UnsupportedProvider,
        );
    }

    #[test]
    fn quota_windows_must_be_exact_fresh_unexpired_and_matching() {
        let proof = subscription_proof("codex");

        let mut provider_mismatch = quota("codex");
        provider_mismatch.provider = "opencode".to_owned();
        assert_refusal(
            &codex_input(&proof, Some(&provider_mismatch)),
            Refusal::ProviderMismatch,
        );

        let mut cross = quota("codex");
        cross.account = "other-account".to_owned();
        assert_refusal(&codex_input(&proof, Some(&cross)), Refusal::CrossAccount);

        let mut missing_weekly = quota("codex");
        missing_weekly.weekly = None;
        assert_refusal(
            &codex_input(&proof, Some(&missing_weekly)),
            Refusal::MissingWindow {
                window: Window::Weekly,
            },
        );

        let mut estimated = quota("codex");
        estimated.data_confidence = DataConfidence::Estimated;
        assert_refusal(
            &codex_input(&proof, Some(&estimated)),
            Refusal::EstimatedWindow {
                window: Window::FiveHour,
            },
        );

        let mut future = quota("codex");
        future.weekly = Some(WindowReading {
            observed_at: now() + chrono::TimeDelta::seconds(1),
            ..reading(200)
        });
        assert_refusal(
            &codex_input(&proof, Some(&future)),
            Refusal::FutureWindow {
                window: Window::Weekly,
            },
        );

        let mut stale = quota("codex");
        stale.weekly = Some(WindowReading {
            observed_at: now() - chrono::TimeDelta::seconds(2101),
            ..reading(200)
        });
        assert_refusal(
            &codex_input(&proof, Some(&stale)),
            Refusal::StaleWindow {
                window: Window::Weekly,
            },
        );

        let mut expired = quota("codex");
        expired.weekly = Some(WindowReading {
            resets_at: Some(now()),
            ..reading(200)
        });
        assert_refusal(
            &codex_input(&proof, Some(&expired)),
            Refusal::ExpiredWindow {
                window: Window::Weekly,
            },
        );

        let mut no_expiry = quota("codex");
        no_expiry.weekly = Some(WindowReading {
            resets_at: None,
            ..reading(200)
        });
        assert_refusal(
            &codex_input(&proof, Some(&no_expiry)),
            Refusal::MissingWindowExpiry {
                window: Window::Weekly,
            },
        );

        let mut contradictory = quota("codex");
        contradictory.weekly = Some(reading(1001));
        assert_refusal(
            &codex_input(&proof, Some(&contradictory)),
            Refusal::ContradictoryWindow {
                window: Window::Weekly,
            },
        );

        let mut both = quota("codex");
        both.five_hour_absent_at = Some(now() - chrono::TimeDelta::seconds(60));
        assert_refusal(
            &codex_input(&proof, Some(&both)),
            Refusal::ContradictoryWindow {
                window: Window::FiveHour,
            },
        );

        let mut reserve = quota("codex");
        reserve.weekly_reserve_active = true;
        assert_refusal(
            &codex_input(&proof, Some(&reserve)),
            Refusal::WeeklyReserveActive,
        );

        let valid_state = quota("codex");
        let mut exhausted_input = codex_input(&proof, Some(&valid_state));
        exhausted_input.free_tier_exhausted = true;
        assert_refusal(&exhausted_input, Refusal::FreeTierExhausted);
    }

    #[test]
    fn codex_allows_confirmed_fresh_five_hour_absence_but_go_does_not() {
        let proof = subscription_proof("codex");
        let mut absent = quota("codex");
        absent.five_hour = None;
        absent.five_hour_absent_at = Some(now() - chrono::TimeDelta::seconds(60));
        assert!(evaluate(&codex_input(&proof, Some(&absent))).is_ok());

        let mut stale_absent = quota("codex");
        stale_absent.five_hour = None;
        stale_absent.five_hour_absent_at = Some(now() - chrono::TimeDelta::seconds(2101));
        assert_refusal(
            &codex_input(&proof, Some(&stale_absent)),
            Refusal::StaleWindow {
                window: Window::FiveHour,
            },
        );

        let mut future_absent = quota("codex");
        future_absent.five_hour = None;
        future_absent.five_hour_absent_at = Some(now() + chrono::TimeDelta::seconds(1));
        assert_refusal(
            &codex_input(&proof, Some(&future_absent)),
            Refusal::FutureWindow {
                window: Window::FiveHour,
            },
        );

        let go_proof = subscription_proof("opencode");
        let mut go_absent = quota("opencode");
        go_absent.five_hour = None;
        go_absent.five_hour_absent_at = Some(now() - chrono::TimeDelta::seconds(60));
        assert_refusal(
            &go_input(&go_proof, Some(&go_absent)),
            Refusal::MissingWindow {
                window: Window::FiveHour,
            },
        );
    }

    #[test]
    fn threshold_boundaries_and_owner_reserve_are_permille_exact() {
        let proof = subscription_proof("codex");

        // Остаток 51 промилле при пороге 5% проходит, ровно 50 — отказ.
        let mut passing = quota("codex");
        passing.weekly = Some(reading(949));
        assert!(evaluate(&codex_input(&proof, Some(&passing))).is_ok());
        let mut at_limit = quota("codex");
        at_limit.weekly = Some(reading(950));
        assert_refusal(
            &codex_input(&proof, Some(&at_limit)),
            Refusal::BelowThreshold {
                window: Window::Weekly,
            },
        );

        // Порог владельца выше минимума: 20% → 201 проходит, 200 отказывает.
        let danger_state = quota("codex");
        let mut danger20 = codex_input(&proof, Some(&danger_state));
        danger20.settings.danger_remaining_pct = 20;
        let mut state = quota("codex");
        state.weekly = Some(reading(799));
        danger20.quota = Some(&state);
        assert!(evaluate(&danger20).is_ok());
        let mut state = quota("codex");
        state.weekly = Some(reading(800));
        danger20.quota = Some(&state);
        assert_refusal(
            &danger20,
            Refusal::BelowThreshold {
                window: Window::Weekly,
            },
        );

        // Недельный резерв владельца выше красного порога: остаток 200 при резерве 20% отказывает,
        // 201 проходит; пятичасовое окно резервом не затрагивается.
        let reserve_state = quota("codex");
        let mut reserve_input = codex_input(&proof, Some(&reserve_state));
        reserve_input.settings.reserve_remaining_pct = 20;
        let mut state = quota("codex");
        state.weekly = Some(reading(800));
        reserve_input.quota = Some(&state);
        assert_refusal(&reserve_input, Refusal::WeeklyOwnerReserve);
        let mut state = quota("codex");
        state.weekly = Some(reading(799));
        reserve_input.quota = Some(&state);
        assert!(evaluate(&reserve_input).is_ok());
    }

    #[test]
    fn identity_comes_from_explicit_account_not_config_defaults() {
        let proof = subscription_proof("codex");
        let state = quota("codex");
        let mut input = codex_input(&proof, Some(&state));
        input.effective_account = "Bad_Account";
        assert_refusal(&input, Refusal::MissingAccountIdentity);
        let mut input = codex_input(&proof, Some(&state));
        input.machine_id = Uuid::nil();
        assert_refusal(&input, Refusal::MissingMachine);
        let mut input = codex_input(&proof, Some(&state));
        input.model = "";
        assert_refusal(&input, Refusal::WrongModel);
    }

    #[test]
    fn refusal_codes_are_stable_and_distinct() {
        let refusals = [
            Refusal::MissingMachine,
            Refusal::MissingProof,
            Refusal::UnknownEndpoint,
            Refusal::EndpointBasisMismatch,
            Refusal::MissingAccountIdentity,
            Refusal::CrossAccount,
            Refusal::PaidApiNotExcluded,
            Refusal::PaidOverageNotExcluded,
            Refusal::FutureProof,
            Refusal::StaleProof,
            Refusal::MissingProofExpiry,
            Refusal::ExpiredProof,
            Refusal::ContradictoryProof,
            Refusal::WrongModel,
            Refusal::UnsupportedPath,
            Refusal::UnsupportedProvider,
            Refusal::MissingQuotaRow,
            Refusal::ProviderMismatch,
            Refusal::MissingWindow {
                window: Window::Weekly,
            },
            Refusal::EstimatedWindow {
                window: Window::Weekly,
            },
            Refusal::FutureWindow {
                window: Window::Weekly,
            },
            Refusal::StaleWindow {
                window: Window::Weekly,
            },
            Refusal::MissingWindowExpiry {
                window: Window::Weekly,
            },
            Refusal::ExpiredWindow {
                window: Window::Weekly,
            },
            Refusal::ContradictoryWindow {
                window: Window::Weekly,
            },
            Refusal::BelowThreshold {
                window: Window::Weekly,
            },
            Refusal::WeeklyOwnerReserve,
            Refusal::WeeklyReserveActive,
            Refusal::FreeTierExhausted,
            Refusal::FutureZeroCharge,
            Refusal::StaleZeroCharge,
            Refusal::ExpiredZeroCharge,
            Refusal::MissingChargeTier {
                tier: ChargeTier::Input,
            },
            Refusal::NonZeroChargeTier {
                tier: ChargeTier::Input,
            },
            Refusal::InvalidChargeTier {
                tier: ChargeTier::Input,
            },
            Refusal::ZeroFallbackUnproven,
        ];
        let mut codes: Vec<&str> = refusals.iter().map(Refusal::code).collect();
        let total = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), total);
        for code in codes {
            assert!(
                code.chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_' || c.is_ascii_digit()),
                "code {code} is not snake_case ascii"
            );
        }
        assert_eq!(Refusal::MissingQuotaRow.code(), "missing_quota_row");
        assert_eq!(
            Refusal::BelowThreshold {
                window: Window::Monthly
            }
            .code(),
            "remaining_below_threshold"
        );
    }

    async fn owner(pool: &sqlx::PgPool) -> Uuid {
        let owner_id = Uuid::now_v7();
        sqlx::query("insert into owners (id) values ($1)")
            .bind(owner_id)
            .execute(pool)
            .await
            .unwrap();
        owner_id
    }

    async fn insert_limits(
        pool: &sqlx::PgPool,
        provider: &str,
        account: &str,
        observed_at: DateTime<Utc>,
    ) {
        sqlx::query(
            "insert into provider_limits
                (provider, account,
                 five_hour_used_permille, five_hour_resets_at, five_hour_observed_at,
                 weekly_used_permille, weekly_resets_at, weekly_observed_at,
                 monthly_used_permille, monthly_resets_at, monthly_observed_at)
             values ($1,$2, 100,$3,$4, 200,$3,$4, 300,$3,$4)",
        )
        .bind(provider)
        .bind(account)
        .bind(now() + chrono::TimeDelta::days(1))
        .bind(observed_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn tx_request<'a>(proof: &'a ObservedProof) -> TxRequest<'a> {
        TxRequest {
            harness: SuggestionHarness::Codex,
            model: "gpt-6.1-sol",
            machine_id: Uuid::from_u128(1),
            effective_account: "owner",
            proof: Some(proof),
            now: now(),
        }
    }

    #[tokio::test]
    async fn tx_helper_reads_actual_row_on_same_connection() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        insert_limits(
            &pool,
            "codex",
            "owner",
            now() - chrono::TimeDelta::seconds(60),
        )
        .await;
        let proof = subscription_proof("codex");
        let mut conn = pool.acquire().await.unwrap();
        let admitted = admit_in_tx(
            &mut conn,
            owner_id,
            &LimitsConfig::default(),
            tx_request(&proof),
        )
        .await
        .unwrap();
        assert_eq!(
            admitted.basis,
            AdmittedBasis::Subscription { provider: "codex" }
        );
    }

    #[tokio::test]
    async fn tx_helper_never_inserts_or_borrows_another_account_row() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        // Строка есть только у другой учётной записи: точной пары нет, и создавать её нельзя.
        insert_limits(
            &pool,
            "codex",
            "other-account",
            now() - chrono::TimeDelta::seconds(60),
        )
        .await;
        let proof = subscription_proof("codex");
        let mut conn = pool.acquire().await.unwrap();
        let error = admit_in_tx(
            &mut conn,
            owner_id,
            &LimitsConfig::default(),
            tx_request(&proof),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            AdmissionError::Refusal(Refusal::MissingQuotaRow)
        ));
        let exact: i64 = sqlx::query_scalar(
            "select count(*) from provider_limits where provider='codex' and account='owner'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(exact, 0, "the helper must not manufacture a backing row");
    }

    #[tokio::test]
    async fn tx_helper_refuses_stale_stored_row() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        insert_limits(
            &pool,
            "codex",
            "owner",
            now() - chrono::TimeDelta::seconds(2101),
        )
        .await;
        let proof = subscription_proof("codex");
        let mut conn = pool.acquire().await.unwrap();
        let error = admit_in_tx(
            &mut conn,
            owner_id,
            &LimitsConfig::default(),
            tx_request(&proof),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            AdmissionError::Refusal(Refusal::StaleWindow {
                window: Window::FiveHour
            })
        ));
    }
}
