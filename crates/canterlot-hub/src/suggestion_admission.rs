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
//! доказательством Go (не `opencode/*` Zen); единственный нулевой путь первого
//! выпуска — `opencode-go/<id>-free`, и только со свежей проверенной нулевой ценой
//! по каждой значимой категории, без запасного платного пути, а также с теми же
//! окнами Go, что и подписка. Суффикс — лишь фильтр, никогда не доказательство.
//! Все прочие пути отклоняются с типизированным отказом.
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
//! `invalid_charge_tier`, `zero_fallback_unproven`, `proof_binding_mismatch`,
//! `missing_window_corroboration`, `corroboration_mismatch`.
//!
//! Общий флаг точности строки `provider_limits` не доказательство: запись одного
//! точного окна может скрыть оценку другого. Поэтому каждое применимое окно обязано
//! подтверждаться отдельным точным наблюдением из того же доверенного доказательства,
//! дословно совпадающим с сохранённой строкой (значение, время наблюдения, сброс,
//! а для отсутствующего пятичасового окна — время отметки об отсутствии).
//! Вызывающий обязан поставлять такое подтверждение; без него — отказ. Доказательство
//! привязано к точным ожидаемым харнессу, полной модели и машине, а не только к
//! учётной записи, и не переиспользуется для другого контекста.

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

/// Точное наблюдение биллинга из доверенного процесса. Привязано к ожидаемому
/// контексту: доказательство для другого харнесса, модели или машины не проходит.
#[derive(Clone, PartialEq, Eq)]
pub struct ObservedProof {
    /// Харнесс, для которого процесс наблюдал этот режим оплаты.
    pub harness: SuggestionHarness,
    /// Полный подтверждённый id модели этого наблюдения.
    pub model: String,
    pub machine_id: Uuid,
    /// Учётная запись, названная процессом из данных входа провайдера.
    pub account: String,
    pub observed_at: DateTime<Utc>,
    /// Срок действия наблюдения; без него доказательство не работает.
    pub expires_at: Option<DateTime<Utc>>,
    pub endpoint: EndpointKind,
    pub paid_api: PaidRisk,
    pub paid_overage: PaidOverageRisk,
    pub basis: BillingBasis,
    /// Отдельное точное подтверждение окон из того же доверенного источника.
    /// Общий флаг точности сохранённой строки доказательством не считается.
    pub corroboration: Option<QuotaCorroboration>,
}

// Учётная запись в наблюдении может быть идентификатором входа провайдера:
// в отладку и журналы она открытым текстом не попадает.
impl std::fmt::Debug for ObservedProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObservedProof")
            .field("harness", &self.harness)
            .field("model", &self.model)
            .field("machine_id", &self.machine_id)
            .field("account", &"<redacted>")
            .field("observed_at", &self.observed_at)
            .field("expires_at", &self.expires_at)
            .field("endpoint", &self.endpoint)
            .field("paid_api", &self.paid_api)
            .field("paid_overage", &self.paid_overage)
            .field("basis", &self.basis)
            .field("corroboration", &self.corroboration)
            .finish()
    }
}

/// Одно окно, подтверждённое отдельным точным наблюдением доверенного источника.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorroboratedWindow {
    pub reading: WindowReading,
    pub confidence: DataConfidence,
}

/// Подтверждение одного окна: присутствуют точные показания либо (только для
/// пятичасового окна) подтверждение его отсутствия с отметкой времени.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCorroboration {
    Present(CorroboratedWindow),
    Absent { observed_at: DateTime<Utc> },
}

/// Послойные подтверждения окон одной пары. Отсутствие поля — окно не подтверждено.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaCorroboration {
    pub five_hour: Option<WindowCorroboration>,
    pub weekly: Option<WindowCorroboration>,
    pub monthly: Option<WindowCorroboration>,
}

/// Одно окно квоты в пермилле расхода.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowReading {
    pub used_permille: u16,
    pub observed_at: DateTime<Utc>,
    pub resets_at: Option<DateTime<Utc>>,
}

/// Состояние квоты одной пары (провайдер, учётная запись) из хранилища хаба.
#[derive(Clone, PartialEq, Eq)]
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
#[derive(Clone, PartialEq, Eq)]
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
#[derive(Clone, PartialEq, Eq)]
pub struct TxRequest<'a> {
    pub harness: SuggestionHarness,
    pub model: &'a str,
    pub machine_id: Uuid,
    pub effective_account: &'a str,
    pub proof: Option<&'a ObservedProof>,
    pub now: DateTime<Utc>,
}

// Метки учётных записей в отладку открытым текстом не попадают.
impl std::fmt::Debug for QuotaState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotaState")
            .field("provider", &self.provider)
            .field("account", &"<redacted>")
            .field("data_confidence", &self.data_confidence)
            .field("five_hour", &self.five_hour)
            .field("weekly", &self.weekly)
            .field("monthly", &self.monthly)
            .field("five_hour_absent_at", &self.five_hour_absent_at)
            .field("weekly_reserve_active", &self.weekly_reserve_active)
            .finish()
    }
}

impl std::fmt::Debug for AdmissionInput<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdmissionInput")
            .field("harness", &self.harness)
            .field("model", &self.model)
            .field("machine_id", &self.machine_id)
            .field("effective_account", &"<redacted>")
            .field("proof", &self.proof)
            .field("quota", &self.quota)
            .field("settings", &self.settings)
            .field("free_tier_exhausted", &self.free_tier_exhausted)
            .field("now", &self.now)
            .field("fresh_for", &self.fresh_for)
            .finish()
    }
}

impl std::fmt::Debug for TxRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TxRequest")
            .field("harness", &self.harness)
            .field("model", &self.model)
            .field("machine_id", &self.machine_id)
            .field("effective_account", &"<redacted>")
            .field("proof", &self.proof)
            .field("now", &self.now)
            .finish()
    }
}

/// Пропущенный в запрос режим после всех проверок.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmittedBasis {
    Subscription { provider: &'static str },
    ZeroPriced,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Admission {
    pub basis: AdmittedBasis,
    pub account: String,
}

// Как и в наблюдении, метка учётной записи в отладку открытым текстом не попадает.
impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission")
            .field("basis", &self.basis)
            .field("account", &"<redacted>")
            .finish()
    }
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
    #[error("proof_binding_mismatch")]
    ProofBindingMismatch,
    #[error("missing_window_corroboration")]
    MissingWindowCorroboration { window: Window },
    #[error("corroboration_mismatch")]
    CorroborationMismatch { window: Window },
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
            Refusal::ProofBindingMismatch => "proof_binding_mismatch",
            Refusal::MissingWindowCorroboration { .. } => "missing_window_corroboration",
            Refusal::CorroborationMismatch { .. } => "corroboration_mismatch",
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

fn well_formed_model(model: &str) -> bool {
    !model.is_empty()
        && model == model.trim()
        && !model.starts_with('/')
        && !model.ends_with('/')
        && !model.split('/').any(|segment| segment.is_empty())
        && model.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

fn single_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && c != '/')
}

fn corroboration_for(proof: &ObservedProof, window: Window) -> Option<&WindowCorroboration> {
    let corroboration = proof.corroboration.as_ref()?;
    match window {
        Window::FiveHour => corroboration.five_hour.as_ref(),
        Window::Weekly => corroboration.weekly.as_ref(),
        Window::Monthly => corroboration.monthly.as_ref(),
        Window::WeeklyFable => None,
    }
}

fn check_present_corroboration(
    proof: &ObservedProof,
    window: Window,
    reading: &WindowReading,
) -> Result<(), Refusal> {
    let Some(corroboration) = corroboration_for(proof, window) else {
        return Err(Refusal::MissingWindowCorroboration { window });
    };
    let WindowCorroboration::Present(corroborated) = corroboration else {
        return Err(Refusal::CorroborationMismatch { window });
    };
    if corroborated.confidence == DataConfidence::Estimated {
        return Err(Refusal::EstimatedWindow { window });
    }
    if corroborated.reading != *reading {
        return Err(Refusal::CorroborationMismatch { window });
    }
    Ok(())
}

fn check_absent_corroboration(
    proof: &ObservedProof,
    absent_at: DateTime<Utc>,
) -> Result<(), Refusal> {
    let window = Window::FiveHour;
    let Some(corroboration) = corroboration_for(proof, window) else {
        return Err(Refusal::MissingWindowCorroboration { window });
    };
    match corroboration {
        WindowCorroboration::Absent { observed_at } if *observed_at == absent_at => Ok(()),
        _ => Err(Refusal::CorroborationMismatch { window }),
    }
}

/// Общая проверка сохранённой квоты и её послойного подтверждения для применимых
/// окон подписки. Провайдер для нулевого Go-пути — тот же `opencode`.
fn check_quota_windows(
    input: &AdmissionInput<'_>,
    proof: &ObservedProof,
    provider: &str,
    subscription: &crate::subscription_registry::Subscription,
) -> Result<(), Refusal> {
    let now = input.now;
    let Some(quota) = input.quota else {
        return Err(Refusal::MissingQuotaRow);
    };
    if quota.provider != provider {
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
                    if provider != "codex" {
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
                    check_absent_corroboration(proof, absent_at)?;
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
        check_present_corroboration(proof, window, reading)?;
    }
    Ok(())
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
    if !well_formed_model(input.model) {
        return Err(Refusal::WrongModel);
    }
    // Доказательство действует только в своём контексте: чужие харнесс, модель
    // или машина не переиспользуются даже при той же учётной записи.
    if proof.harness != input.harness
        || proof.model != input.model
        || proof.machine_id != input.machine_id
        || proof.machine_id == Uuid::nil()
    {
        return Err(Refusal::ProofBindingMismatch);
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
                    // Встроенный путь Codex — один неквалифицированный физический slug:
                    // ни префикса провайдера со слешем, ни пробелов в нём быть не должно.
                    SuggestionHarness::Codex => {
                        if !single_segment(input.model) {
                            return Err(Refusal::WrongModel);
                        }
                    }
                    SuggestionHarness::Pi => {
                        input
                            .model
                            .strip_prefix("openai-codex/")
                            .filter(|rest| single_segment(rest))
                            .ok_or(Refusal::WrongModel)?;
                    }
                    SuggestionHarness::Opencode => return Err(Refusal::UnsupportedPath),
                },
                _ => match input.harness {
                    SuggestionHarness::Opencode => {
                        input
                            .model
                            .strip_prefix("opencode-go/")
                            .filter(|rest| single_segment(rest))
                            .ok_or(Refusal::WrongModel)?;
                    }
                    _ => return Err(Refusal::UnsupportedPath),
                },
            }
            check_quota_windows(input, proof, provider, subscription)?;
            Ok(Admission {
                basis: AdmittedBasis::Subscription { provider },
                account: input.effective_account.to_owned(),
            })
        }
        BillingBasis::ZeroPriced(evidence) => {
            if proof.endpoint != EndpointKind::ZeroPriced {
                return Err(Refusal::EndpointBasisMismatch);
            }
            // Единственный нулевой путь: OpenCode `opencode-go/<id>-free`.
            // Суффикс — только фильтр списка; Zen и произвольные провайдеры запрещены
            // при любом основании, а окна нужны те же, что у подписки Go.
            if input.harness != SuggestionHarness::Opencode {
                return Err(Refusal::UnsupportedPath);
            }
            input
                .model
                .strip_prefix("opencode-go/")
                .and_then(|rest| rest.strip_suffix("-free"))
                .filter(|id| single_segment(id))
                .ok_or(Refusal::WrongModel)?;
            let Some(subscription) = crate::subscription_registry::by_id("opencode") else {
                return Err(Refusal::UnsupportedProvider);
            };
            check_quota_windows(input, proof, "opencode", subscription)?;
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
    window: Window,
) -> Result<Option<WindowReading>, Refusal> {
    // Частичная пара «значение/время» или один лишь срок сброса — противоречивые
    // сохранённые данные: молча выбрасывать их нельзя, предикат обязан отказать.
    match (used, observed_at) {
        (None, None) if resets_at.is_none() => Ok(None),
        (Some(used), Some(observed_at)) => Ok(Some(WindowReading {
            // Вне диапазона базы — заведомо противоречивое значение, предикат откажет.
            used_permille: u16::try_from(used).unwrap_or(u16::MAX),
            observed_at,
            resets_at,
        })),
        _ => Err(Refusal::ContradictoryWindow { window }),
    }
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
    // Нулевой путь первого выпуска — только Go: строка квоты читается и для него.
    let quota_provider: Option<&str> = match request.proof.map(|proof| &proof.basis) {
        Some(BillingBasis::Subscription { provider }) => Some(provider),
        Some(BillingBasis::ZeroPriced(_)) => Some("opencode"),
        None => None,
    };
    let quota_state: Option<QuotaState> = match quota_provider {
        Some(provider) => {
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
            .bind(provider)
            .bind(request.effective_account)
            .fetch_optional(&mut *conn)
            .await?;
            match row {
                None => None,
                Some((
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
                )) => {
                    // Отметка об отсутствии окна допустима лишь при пустых полях окна.
                    if five_hour_absent_at.is_some()
                        && (fh_used.is_some() || fh_observed.is_some() || fh_resets.is_some())
                    {
                        return Err(Refusal::ContradictoryWindow {
                            window: Window::FiveHour,
                        }
                        .into());
                    }
                    Some(QuotaState {
                        provider,
                        account,
                        data_confidence: DataConfidence::from_stored(
                            confidence.as_deref().unwrap_or("exact"),
                        ),
                        five_hour: stored_reading(
                            fh_used,
                            fh_observed,
                            fh_resets,
                            Window::FiveHour,
                        )?,
                        weekly: stored_reading(wk_used, wk_observed, wk_resets, Window::Weekly)?,
                        monthly: stored_reading(mo_used, mo_observed, mo_resets, Window::Monthly)?,
                        five_hour_absent_at,
                        weekly_reserve_active,
                    })
                }
            }
        }
        None => None,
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
            resets_at: Some(now() + chrono::TimeDelta::days(1)),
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

    fn full_corroboration() -> QuotaCorroboration {
        QuotaCorroboration {
            five_hour: Some(WindowCorroboration::Present(CorroboratedWindow {
                reading: reading(100),
                confidence: DataConfidence::Exact,
            })),
            weekly: Some(WindowCorroboration::Present(CorroboratedWindow {
                reading: reading(200),
                confidence: DataConfidence::Exact,
            })),
            monthly: Some(WindowCorroboration::Present(CorroboratedWindow {
                reading: reading(300),
                confidence: DataConfidence::Exact,
            })),
        }
    }

    fn bind(proof: &mut ObservedProof, harness: SuggestionHarness, model: &str) {
        proof.harness = harness;
        proof.model = model.to_owned();
        proof.machine_id = Uuid::from_u128(1);
    }

    fn corroborate(proof: &mut ObservedProof, window: Window, value: WindowReading) {
        let corroborated = WindowCorroboration::Present(CorroboratedWindow {
            reading: value,
            confidence: DataConfidence::Exact,
        });
        let corroboration = proof.corroboration.as_mut().expect("corroboration");
        match window {
            Window::FiveHour => corroboration.five_hour = Some(corroborated),
            Window::Weekly => corroboration.weekly = Some(corroborated),
            Window::Monthly => corroboration.monthly = Some(corroborated),
            Window::WeeklyFable => {}
        }
    }

    fn subscription_proof(provider: &'static str) -> ObservedProof {
        ObservedProof {
            harness: SuggestionHarness::Codex,
            model: "gpt-6.1-sol".to_owned(),
            machine_id: Uuid::from_u128(1),
            account: "owner".to_owned(),
            observed_at: now() - chrono::TimeDelta::seconds(60),
            expires_at: Some(now() + chrono::TimeDelta::hours(1)),
            endpoint: EndpointKind::Subscription,
            paid_api: PaidRisk::Excluded,
            paid_overage: PaidOverageRisk::Excluded,
            basis: BillingBasis::Subscription { provider },
            corroboration: Some(full_corroboration()),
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
            harness: SuggestionHarness::Opencode,
            model: "opencode-go/deepseek-v4.1-flash-free".to_owned(),
            machine_id: Uuid::from_u128(1),
            account: "owner".to_owned(),
            observed_at: now() - chrono::TimeDelta::seconds(60),
            expires_at: Some(now() + chrono::TimeDelta::hours(1)),
            endpoint: EndpointKind::ZeroPriced,
            paid_api: PaidRisk::Excluded,
            paid_overage: PaidOverageRisk::Excluded,
            basis: BillingBasis::ZeroPriced(zero_evidence()),
            corroboration: Some(full_corroboration()),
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
        let mut pi_proof = subscription_proof("codex");
        bind(
            &mut pi_proof,
            SuggestionHarness::Pi,
            "openai-codex/gpt-6.1-sol",
        );
        let mut pi = codex_input(&pi_proof, Some(&state));
        pi.harness = SuggestionHarness::Pi;
        pi.model = "openai-codex/gpt-6.1-sol";
        assert!(evaluate(&pi).is_ok());
        // Отсутствие строки квоты — отказ, а не тихая подмена другой учётной записи.
        assert_refusal(&codex_input(&proof, None), Refusal::MissingQuotaRow);
    }

    #[test]
    fn go_succeeds_and_free_suffix_never_skips_go_quota() {
        let mut proof = subscription_proof("opencode");
        bind(
            &mut proof,
            SuggestionHarness::Opencode,
            "opencode-go/deepseek-v4.1-flash",
        );
        let state = quota("opencode");
        assert!(evaluate(&go_input(&proof, Some(&state))).is_ok());
        let mut free_proof = subscription_proof("opencode");
        bind(
            &mut free_proof,
            SuggestionHarness::Opencode,
            "opencode-go/deepseek-v4.1-flash-free",
        );
        let mut free_labelled = go_input(&free_proof, Some(&state));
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
        let mut labelled = go_input(&free_proof, Some(&missing));
        labelled.model = "opencode-go/deepseek-v4.1-flash-free";
        assert_refusal(
            &labelled,
            Refusal::MissingWindow {
                window: Window::Monthly,
            },
        );
    }

    #[test]
    fn zero_priced_go_free_succeeds_with_go_quota_and_zero_tiers() {
        let proof = zero_proof();
        let state = quota("opencode");
        let mut input = codex_input(&proof, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
        let admitted = evaluate(&input).unwrap();
        assert_eq!(admitted.basis, AdmittedBasis::ZeroPriced);
        // Прежний «домашний» путь больше не допустим ни при каком нулевом доказательстве.
        let mut home_proof = zero_proof();
        bind(&mut home_proof, SuggestionHarness::Pi, "home-gemma/27b");
        let mut home = codex_input(&home_proof, Some(&state));
        home.harness = SuggestionHarness::Pi;
        home.model = "home-gemma/27b";
        assert_refusal(&home, Refusal::UnsupportedPath);

        let mut nonzero = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut nonzero.basis {
            evidence.output_per_million = Some(1);
        }
        let mut input = codex_input(&nonzero, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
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
        let mut input = codex_input(&missing_tier, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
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
        let mut input = codex_input(&negative, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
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
        let mut input = codex_input(&fallback, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
        assert_refusal(&input, Refusal::ZeroFallbackUnproven);
        let mut stale = zero_proof();
        if let BillingBasis::ZeroPriced(evidence) = &mut stale.basis {
            evidence.verified_at = now() - chrono::TimeDelta::seconds(2101);
        }
        let mut input = codex_input(&stale, Some(&state));
        input.harness = SuggestionHarness::Opencode;
        input.model = "opencode-go/deepseek-v4.1-flash-free";
        assert_refusal(&input, Refusal::StaleZeroCharge);
    }

    #[test]
    fn zero_priced_must_not_bypass_allowlist_or_go_quota() {
        // Zen запрещён при любом основании, в том числе нулевом.
        let mut zen_proof = zero_proof();
        bind(
            &mut zen_proof,
            SuggestionHarness::Opencode,
            "opencode/some-zen-model-free",
        );
        let mut zen = codex_input(&zen_proof, None);
        zen.harness = SuggestionHarness::Opencode;
        zen.model = "opencode/some-zen-model-free";
        assert_refusal(&zen, Refusal::WrongModel);
        // Go-free без строки квоты Go проходить не должен.
        let proof = zero_proof();
        let mut go_free = codex_input(&proof, None);
        go_free.harness = SuggestionHarness::Opencode;
        go_free.model = "opencode-go/deepseek-v4.1-flash-free";
        assert_refusal(&go_free, Refusal::MissingQuotaRow);
        // Нулевое основание вне opencode-go/*-free недопустимо.
        let mut arbitrary_proof = zero_proof();
        bind(
            &mut arbitrary_proof,
            SuggestionHarness::Codex,
            "gpt-6.1-sol",
        );
        let arbitrary = codex_input(&arbitrary_proof, None);
        assert_refusal(&arbitrary, Refusal::UnsupportedPath);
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
        let codex_state = quota("codex");
        // Pi без точного префикса подписочного провайдера.
        let mut pi_proof = subscription_proof("codex");
        bind(&mut pi_proof, SuggestionHarness::Pi, "kimi-coding/k3");
        let mut pi_wrong = codex_input(&pi_proof, Some(&codex_state));
        pi_wrong.harness = SuggestionHarness::Pi;
        pi_wrong.model = "kimi-coding/k3";
        assert_refusal(&pi_wrong, Refusal::WrongModel);
        let mut pi_empty_proof = subscription_proof("codex");
        bind(&mut pi_empty_proof, SuggestionHarness::Pi, "openai-codex/");
        let mut pi_empty = codex_input(&pi_empty_proof, Some(&codex_state));
        pi_empty.harness = SuggestionHarness::Pi;
        pi_empty.model = "openai-codex/";
        assert_refusal(&pi_empty, Refusal::WrongModel);
        // OpenCode с подпиской Codex — неподдерживаемый путь, а не вывод по префиксу.
        let mut oc_proof = subscription_proof("codex");
        bind(
            &mut oc_proof,
            SuggestionHarness::Opencode,
            "opencode-go/deepseek-v4.1-flash",
        );
        let mut oc_wrong = codex_input(&oc_proof, Some(&codex_state));
        oc_wrong.harness = SuggestionHarness::Opencode;
        oc_wrong.model = "opencode-go/deepseek-v4.1-flash";
        assert_refusal(&oc_wrong, Refusal::UnsupportedPath);

        let mut go_proof = subscription_proof("opencode");
        bind(
            &mut go_proof,
            SuggestionHarness::Opencode,
            "opencode/some-zen-model",
        );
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
        let absent_at = now() - chrono::TimeDelta::seconds(60);
        let mut proof = subscription_proof("codex");
        proof.corroboration.as_mut().unwrap().five_hour = Some(WindowCorroboration::Absent {
            observed_at: absent_at,
        });
        let mut absent = quota("codex");
        absent.five_hour = None;
        absent.five_hour_absent_at = Some(absent_at);
        assert!(evaluate(&codex_input(&proof, Some(&absent))).is_ok());

        let proof = subscription_proof("codex");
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

        let mut go_proof = subscription_proof("opencode");
        bind(
            &mut go_proof,
            SuggestionHarness::Opencode,
            "opencode-go/deepseek-v4.1-flash",
        );
        let mut go_absent = quota("opencode");
        go_absent.five_hour = None;
        go_absent.five_hour_absent_at = Some(absent_at);
        assert_refusal(
            &go_input(&go_proof, Some(&go_absent)),
            Refusal::MissingWindow {
                window: Window::FiveHour,
            },
        );
    }

    #[test]
    fn threshold_boundaries_and_owner_reserve_are_permille_exact() {
        // Остаток 51 промилле при пороге 5% проходит, ровно 50 — отказ.
        let mut proof = subscription_proof("codex");
        corroborate(&mut proof, Window::Weekly, reading(949));
        let mut passing = quota("codex");
        passing.weekly = Some(reading(949));
        assert!(evaluate(&codex_input(&proof, Some(&passing))).is_ok());
        let mut at_limit_proof = subscription_proof("codex");
        corroborate(&mut at_limit_proof, Window::Weekly, reading(950));
        let mut at_limit = quota("codex");
        at_limit.weekly = Some(reading(950));
        assert_refusal(
            &codex_input(&at_limit_proof, Some(&at_limit)),
            Refusal::BelowThreshold {
                window: Window::Weekly,
            },
        );

        // Порог владельца выше минимума: 20% → 201 проходит, 200 отказывает.
        let mut danger_proof = subscription_proof("codex");
        corroborate(&mut danger_proof, Window::Weekly, reading(799));
        let mut danger20_state = quota("codex");
        danger20_state.weekly = Some(reading(799));
        let mut danger20 = codex_input(&danger_proof, Some(&danger20_state));
        danger20.settings.danger_remaining_pct = 20;
        assert!(evaluate(&danger20).is_ok());
        let mut danger20_at = codex_input(&danger_proof, Some(&danger20_state));
        danger20_at.settings.danger_remaining_pct = 20;
        let mut at_state = quota("codex");
        at_state.weekly = Some(reading(800));
        danger20_at.quota = Some(&at_state);
        danger20_at.settings.danger_remaining_pct = 20;
        assert_refusal(
            &danger20_at,
            Refusal::BelowThreshold {
                window: Window::Weekly,
            },
        );

        // Недельный резерв владельца выше красного порога: остаток 200 при резерве 20% отказывает,
        // 201 проходит; пятичасовое окно резервом не затрагивается.
        let mut reserve_proof = subscription_proof("codex");
        corroborate(&mut reserve_proof, Window::Weekly, reading(800));
        let mut reserve_state = quota("codex");
        reserve_state.weekly = Some(reading(800));
        let mut reserve_input = codex_input(&reserve_proof, Some(&reserve_state));
        reserve_input.settings.reserve_remaining_pct = 20;
        assert_refusal(&reserve_input, Refusal::WeeklyOwnerReserve);
        let mut reserve_ok_proof = subscription_proof("codex");
        corroborate(&mut reserve_ok_proof, Window::Weekly, reading(799));
        let mut reserve_ok_state = quota("codex");
        reserve_ok_state.weekly = Some(reading(799));
        let mut reserve_ok = codex_input(&reserve_ok_proof, Some(&reserve_ok_state));
        reserve_ok.settings.reserve_remaining_pct = 20;
        assert!(evaluate(&reserve_ok).is_ok());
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
            Refusal::ProofBindingMismatch,
            Refusal::MissingWindowCorroboration {
                window: Window::Weekly,
            },
            Refusal::CorroborationMismatch {
                window: Window::Weekly,
            },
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

    #[test]
    fn proof_binding_mismatch_and_debug_redaction() {
        let state = quota("codex");
        let mut wrong_harness = subscription_proof("codex");
        bind(&mut wrong_harness, SuggestionHarness::Pi, "gpt-6.1-sol");
        assert_refusal(
            &codex_input(&wrong_harness, Some(&state)),
            Refusal::ProofBindingMismatch,
        );
        let mut wrong_model = subscription_proof("codex");
        bind(&mut wrong_model, SuggestionHarness::Codex, "other-model");
        assert_refusal(
            &codex_input(&wrong_model, Some(&state)),
            Refusal::ProofBindingMismatch,
        );
        let mut wrong_machine = subscription_proof("codex");
        wrong_machine.machine_id = Uuid::from_u128(2);
        assert_refusal(
            &codex_input(&wrong_machine, Some(&state)),
            Refusal::ProofBindingMismatch,
        );
        // Метка учётной записи открытым текстом в Debug не попадает.
        let proof = subscription_proof("codex");
        let rendered = format!("{proof:?}");
        assert!(
            !rendered.contains("owner"),
            "debug leaks account: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        let admitted = evaluate(&codex_input(&proof, Some(&state))).unwrap();
        let rendered = format!("{admitted:?}");
        assert!(
            !rendered.contains("owner"),
            "debug leaks account: {rendered}"
        );
    }

    #[test]
    fn corroboration_is_required_and_must_agree_with_stored_row() {
        let state = quota("codex");
        // Сохранённый общий флаг Exact сам по себе не доказательство (маскировка):
        // без послойного подтверждения — отказ до окон.
        let mut no_corroboration = subscription_proof("codex");
        no_corroboration.corroboration = None;
        assert_refusal(
            &codex_input(&no_corroboration, Some(&state)),
            Refusal::MissingWindowCorroboration {
                window: Window::FiveHour,
            },
        );
        let mut missing_weekly = subscription_proof("codex");
        missing_weekly.corroboration.as_mut().unwrap().weekly = None;
        assert_refusal(
            &codex_input(&missing_weekly, Some(&state)),
            Refusal::MissingWindowCorroboration {
                window: Window::Weekly,
            },
        );
        let mut mismatch = subscription_proof("codex");
        corroborate(&mut mismatch, Window::Weekly, reading(201));
        assert_refusal(
            &codex_input(&mismatch, Some(&state)),
            Refusal::CorroborationMismatch {
                window: Window::Weekly,
            },
        );
        let mut estimated = subscription_proof("codex");
        estimated.corroboration.as_mut().unwrap().weekly =
            Some(WindowCorroboration::Present(CorroboratedWindow {
                reading: reading(200),
                confidence: DataConfidence::Estimated,
            }));
        assert_refusal(
            &codex_input(&estimated, Some(&state)),
            Refusal::EstimatedWindow {
                window: Window::Weekly,
            },
        );
        // Отсутствующее окно требует подтверждения именно отсутствия, а не показаний.
        let proof = subscription_proof("codex");
        let mut absent_state = quota("codex");
        absent_state.five_hour = None;
        absent_state.five_hour_absent_at = Some(now() - chrono::TimeDelta::seconds(60));
        assert_refusal(
            &codex_input(&proof, Some(&absent_state)),
            Refusal::CorroborationMismatch {
                window: Window::FiveHour,
            },
        );
        // Подтверждение отсутствия обязано совпадать и по отметке времени.
        let mut wrong_time = subscription_proof("codex");
        wrong_time.corroboration.as_mut().unwrap().five_hour = Some(WindowCorroboration::Absent {
            observed_at: now() - chrono::TimeDelta::seconds(120),
        });
        assert_refusal(
            &codex_input(&wrong_time, Some(&absent_state)),
            Refusal::CorroborationMismatch {
                window: Window::FiveHour,
            },
        );
    }

    #[test]
    fn codex_harness_requires_unqualified_physical_model_slug() {
        let state = quota("codex");
        // Обычный неквалифицированный slug Codex с совпадающим доказательством проходит.
        let proof = subscription_proof("codex");
        assert!(evaluate(&codex_input(&proof, Some(&state))).is_ok());
        // Квалифицированный чужой id с тем же совпадающим доказательством недопустим:
        // префикс провайдера в модели Codex не является допустимым физическим slug.
        let mut zen_proof = subscription_proof("codex");
        bind(
            &mut zen_proof,
            SuggestionHarness::Codex,
            "opencode/some-zen-model",
        );
        let mut zen = codex_input(&zen_proof, Some(&state));
        zen.model = "opencode/some-zen-model";
        assert_refusal(&zen, Refusal::WrongModel);
        let mut go_proof = subscription_proof("codex");
        bind(
            &mut go_proof,
            SuggestionHarness::Codex,
            "opencode-go/deepseek-v4.1-flash",
        );
        let mut go = codex_input(&go_proof, Some(&state));
        go.model = "opencode-go/deepseek-v4.1-flash";
        assert_refusal(&go, Refusal::WrongModel);
    }

    #[test]
    fn quota_and_request_debug_redacts_account_identifiers() {
        let state = quota("codex");
        let rendered = format!("{state:?}");
        assert!(
            !rendered.contains("owner"),
            "debug leaks account: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        let proof = subscription_proof("codex");
        let input = codex_input(&proof, Some(&state));
        let rendered = format!("{input:?}");
        assert!(
            !rendered.contains("owner"),
            "debug leaks account: {rendered}"
        );
        let request = tx_request(&proof);
        let rendered = format!("{request:?}");
        assert!(
            !rendered.contains("owner"),
            "debug leaks account: {rendered}"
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
    async fn tx_helper_zero_go_free_reads_go_row() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        insert_limits(
            &pool,
            "opencode",
            "owner",
            now() - chrono::TimeDelta::seconds(60),
        )
        .await;
        let proof = zero_proof();
        let request = TxRequest {
            harness: SuggestionHarness::Opencode,
            model: "opencode-go/deepseek-v4.1-flash-free",
            machine_id: Uuid::from_u128(1),
            effective_account: "owner",
            proof: Some(&proof),
            now: now(),
        };
        let mut conn = pool.acquire().await.unwrap();
        let admitted = admit_in_tx(&mut conn, owner_id, &LimitsConfig::default(), request)
            .await
            .unwrap();
        assert_eq!(admitted.basis, AdmittedBasis::ZeroPriced);
    }

    #[tokio::test]
    async fn tx_helper_refuses_partial_tuple_and_absent_contradiction() {
        let pool = crate::testkit::db().await;
        let owner_id = owner(&pool).await;
        insert_limits(
            &pool,
            "codex",
            "owner",
            now() - chrono::TimeDelta::seconds(60),
        )
        .await;
        // Частичная пара окна: значение есть, времени наблюдения нет.
        sqlx::query("update provider_limits set weekly_observed_at=null where provider='codex'")
            .execute(&pool)
            .await
            .unwrap();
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
            AdmissionError::Refusal(Refusal::ContradictoryWindow {
                window: Window::Weekly
            })
        ));
        // Отметка об отсутствии при любом поле пятичасового окна противоречива.
        sqlx::query(
            "update provider_limits set weekly_observed_at=$1, five_hour_absent_at=$1              where provider='codex'",
        )
        .bind(now() - chrono::TimeDelta::seconds(60))
        .execute(&pool)
        .await
        .unwrap();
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
            AdmissionError::Refusal(Refusal::ContradictoryWindow {
                window: Window::FiveHour
            })
        ));
        // И при одном лишь сроке сброса пятичасового окна.
        sqlx::query(
            "update provider_limits set five_hour_used_permille=null,              five_hour_observed_at=null where provider='codex'",
        )
        .execute(&pool)
        .await
        .unwrap();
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
            AdmissionError::Refusal(Refusal::ContradictoryWindow {
                window: Window::FiveHour
            })
        ));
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
