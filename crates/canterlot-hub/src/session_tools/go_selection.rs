//! Чистое ядро выбора аккаунта OpenCode Go для Авто и явного выбора.
//!
//! Модуль получает заранее подготовленные вызывающим данные одного уже
//! упорядоченного кандидата харнесс+модель. Здесь нет базы, сети и расчёта
//! прогноза: эффективные пороги уже один раз учитывают резерв, а готовый блок
//! прогноза приходит из существующей политики маршрутизации. Отсутствие
//! намерения аккаунта означает старый путь, а не неявное Авто.
//!
//! Вызывающий обязан отдельно закрепить и проверить машину, профиль и его
//! ревизию, цену, дедупликацию ходов, действующий whitelist, политику и
//! состояние паузы: ядро получает уже подготовленные данные и не обращается к базе.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::limits::Window;

const SELECTION_WINDOWS: [Window; 3] = [Window::FiveHour, Window::Weekly, Window::Monthly];

/// Стоимость одного хода K по умолчанию — 5 п.п.
pub const DEFAULT_TURN_COST: u8 = 5;

/// Целая стоимость хода K в диапазоне 0..=100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnCost(u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnCostError;

impl TurnCost {
    pub fn new(value: i16) -> Result<Self, TurnCostError> {
        if (0..=100).contains(&value) {
            Ok(Self(value as u8))
        } else {
            Err(TurnCostError)
        }
    }

    pub fn get(self) -> u8 {
        self.0
    }
}

impl Default for TurnCost {
    fn default() -> Self {
        Self(DEFAULT_TURN_COST)
    }
}

/// Доверенная идентичность выбранного кандидата.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateIdentity {
    pub harness: String,
    pub model: String,
}

/// Доверенная идентичность аккаунта для этого кандидата.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AccountIdentity {
    pub harness: String,
    pub model: String,
    pub account: String,
}

/// Намерение аккаунта у кандидата. Пустое поле — старый путь, не Авто.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountIntent {
    Absent,
    Explicit(String),
    Auto,
}

/// Кто просит назначение. Разовое одобрение конкретного явного выбора
/// делегата не даёт согласия на Авто.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    Owner,
    Delegate { can_request_approval: bool },
}

/// Постоянные права пары и разовое одобрение точного явного назначения.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountPermissions {
    pub auto_eligible: bool,
    pub delegates_allowed: bool,
    pub explicit_approval_granted: bool,
}

/// Эффективные пороги трёх окон после однократного учёта резерва.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EffectiveThresholds {
    pub five_hour: f64,
    pub weekly: f64,
    pub monthly: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountStatus {
    Ready,
    Error,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WindowStatus {
    Ok,
    RateLimited,
    Exhausted,
    Unknown,
}

/// Готовый результат проверки прогноза существующей политикой маршрутизации.
/// Ядро не пересчитывает темп и не даёт бонуса за близкий сброс.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForecastVerdict {
    NoForecast,
    Clear,
    Blocked { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowReading {
    pub used_percent: f64,
    pub freshness: Freshness,
    pub status: WindowStatus,
    pub forecast: ForecastVerdict,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaidWindows {
    pub five_hour: Option<WindowReading>,
    pub weekly: Option<WindowReading>,
    pub monthly: Option<WindowReading>,
}

/// Доказательство тарификации. `Unknown` идёт по платным правилам, не как бесплатный.
/// Неизвестная цена никогда не разрешает перевод прежде бесплатной пары на платную:
/// вызывающий обязан заново проверить неизменяемую цену до выдачи назначения.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BillingEvidence {
    Paid,
    Free,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountEligibility {
    Eligible,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HardAccessBlock {
    AccessDenied,
    AuthUnavailable,
    BindingConflict,
    ProfileUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeneralBlock {
    PolicyFiltered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParallelCapacity {
    pub active: u64,
    pub limit: Option<u64>,
}

/// Нагрузка пары: платные ходы до отсечения снимком и отдельная бесплатная
/// нагрузка для сравнения бесплатных аккаунтов.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Workload {
    pub active_paid: u64,
    pub awaiting_reflection_paid: u64,
    pub free: u64,
}

impl Workload {
    pub fn unobserved_paid(self) -> u64 {
        self.active_paid
            .saturating_add(self.awaiting_reflection_paid)
    }
}

/// Вход одного аккаунта для уже выбранного кандидата харнесс+модель.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountInput {
    pub identity: AccountIdentity,
    pub permissions: AccountPermissions,
    pub eligibility: AccountEligibility,
    pub hard_access: Option<HardAccessBlock>,
    pub thresholds: EffectiveThresholds,
    pub status: AccountStatus,
    pub windows: PaidWindows,
    pub billing: BillingEvidence,
    /// Отдельный бесплатный запрет пары, подготовленный вызывающим.
    pub free_blocked: bool,
    pub reserve_active: bool,
    pub parallel: ParallelCapacity,
    pub workload: Workload,
    /// Возможная платная нагрузка вне пары, используемая только в прогнозе Авто.
    pub historical_paid: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectionInput<'a> {
    pub candidate: CandidateIdentity,
    pub intent: AccountIntent,
    pub actor: Actor,
    pub turn_cost: TurnCost,
    pub general_block: Option<GeneralBlock>,
    /// «Запустить сейчас» снимает только мягкие пороги политики, но не
    /// права, цену, бесплатный запрет и известную исчерпанность.
    pub bypass_soft_threshold: bool,
    pub accounts: &'a [AccountInput],
}

/// Структурные факты расчёта Авто для предпросмотра и отказа.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreFacts {
    pub margin: f64,
    pub k: u8,
    pub active_paid: u64,
    pub awaiting_reflection_paid: u64,
    #[serde(default)]
    pub historical_paid: u64,
    pub unobserved: u64,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectedAccount {
    pub identity: AccountIdentity,
    pub basis: SelectionBasis,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SelectionBasis {
    Explicit,
    AutoPaid(ScoreFacts),
    AutoFree { workload: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoMatchReason {
    NoEligibleAccount,
    ExplicitAccountNotFound,
    AmbiguousIdentity,
    MixedBilling,
    NoPositiveAutoScore,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectionOutcome {
    Legacy,
    Selected(SelectedAccount),
    NoMatch(NoMatchReason),
}

#[derive(Clone, Debug, PartialEq)]
pub enum AccountResult {
    Selected(SelectionBasis),
    Refused(Refusal),
}

/// Структурная причина отказа аккаунта.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Refusal {
    DuplicateIdentity,
    IdentityMismatch,
    NotExplicitAccount,
    NotAutoEligible,
    DelegatesNotAllowed,
    ApprovalRequired,
    ApprovalDisallowed,
    GeneralBlocked(GeneralBlock),
    HardAccessBlocked(HardAccessBlock),
    AccountUnavailable,
    FreeBlocked,
    MixedBilling,
    ReserveActive,
    ParallelBusy {
        active: u64,
        limit: u64,
    },
    AccountStatus(AccountStatus),
    InvalidThreshold(Window),
    InvalidUsage(Window),
    MissingWindow(Window),
    StaleWindow(Window),
    WindowStatus {
        window: Window,
        status: WindowStatus,
    },
    WindowExhausted(Window),
    OverThreshold {
        window: Window,
    },
    ForecastBlocked {
        window: Window,
        reason: String,
    },
    ScoreNotPositive,
    Outranked,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccountDecision {
    pub identity: AccountIdentity,
    pub result: AccountResult,
    pub score: Option<ScoreFacts>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectionDecision {
    pub outcome: SelectionOutcome,
    pub accounts: Vec<AccountDecision>,
}

impl Refusal {
    /// Короткий машинный код причины для трасс предпросмотра и отказов.
    pub fn code(&self) -> String {
        fn window_name(window: crate::limits::Window) -> &'static str {
            window.as_str()
        }
        fn status_name(status: AccountStatus) -> &'static str {
            match status {
                AccountStatus::Ready => "ready",
                AccountStatus::Error => "error",
                AccountStatus::Unknown => "unknown",
            }
        }
        fn window_status_name(status: WindowStatus) -> &'static str {
            match status {
                WindowStatus::Ok => "ok",
                WindowStatus::RateLimited => "rate_limited",
                WindowStatus::Exhausted => "exhausted",
                WindowStatus::Unknown => "unknown",
            }
        }
        match self {
            Refusal::DuplicateIdentity => "duplicate_identity".to_owned(),
            Refusal::IdentityMismatch => "identity_mismatch".to_owned(),
            Refusal::NotExplicitAccount => "not_explicit_account".to_owned(),
            Refusal::NotAutoEligible => "not_auto_eligible".to_owned(),
            Refusal::DelegatesNotAllowed => "delegates_not_allowed".to_owned(),
            Refusal::ApprovalRequired => "approval_required".to_owned(),
            Refusal::ApprovalDisallowed => "approval_disallowed".to_owned(),
            Refusal::GeneralBlocked(_) => "general_blocked".to_owned(),
            Refusal::HardAccessBlocked(block) => match block {
                HardAccessBlock::AccessDenied => "hard_access_denied".to_owned(),
                HardAccessBlock::AuthUnavailable => "hard_auth_unavailable".to_owned(),
                HardAccessBlock::BindingConflict => "hard_binding_conflict".to_owned(),
                HardAccessBlock::ProfileUnavailable => "hard_profile_unavailable".to_owned(),
            },
            Refusal::AccountUnavailable => "account_unavailable".to_owned(),
            Refusal::FreeBlocked => "free_blocked".to_owned(),
            Refusal::MixedBilling => "mixed_billing".to_owned(),
            Refusal::ReserveActive => "reserve_active".to_owned(),
            Refusal::ParallelBusy { active, limit } => {
                format!("parallel_busy:{active}/{limit}")
            }
            Refusal::AccountStatus(status) => format!("account_status:{}", status_name(*status)),
            Refusal::InvalidThreshold(window) => {
                format!("invalid_threshold:{}", window_name(*window))
            }
            Refusal::InvalidUsage(window) => format!("invalid_usage:{}", window_name(*window)),
            Refusal::MissingWindow(window) => format!("missing_window:{}", window_name(*window)),
            Refusal::StaleWindow(window) => format!("stale_window:{}", window_name(*window)),
            Refusal::WindowStatus { window, status } => format!(
                "window_status:{}:{}",
                window_name(*window),
                window_status_name(*status)
            ),
            Refusal::WindowExhausted(window) => {
                format!("window_exhausted:{}", window_name(*window))
            }
            Refusal::OverThreshold { window } => {
                format!("over_threshold:{}", window_name(*window))
            }
            Refusal::ForecastBlocked { window, .. } => {
                format!("forecast_blocked:{}", window_name(*window))
            }
            Refusal::ScoreNotPositive => "score_not_positive".to_owned(),
            Refusal::Outranked => "outranked".to_owned(),
        }
    }
}

/// Выбирает аккаунт для одного уже упорядоченного кандидата.
pub fn select(input: &SelectionInput<'_>) -> SelectionDecision {
    match &input.intent {
        AccountIntent::Absent => SelectionDecision {
            outcome: SelectionOutcome::Legacy,
            accounts: Vec::new(),
        },
        AccountIntent::Explicit(target) => select_explicit(input, target),
        AccountIntent::Auto => select_auto(input),
    }
}

enum AutoState {
    Refused {
        refusal: Refusal,
        score: Option<ScoreFacts>,
        reason: String,
    },
    EligiblePaid(ScoreFacts),
    EligibleFree(u64),
}

fn duplicate_identity_flags(accounts: &[AccountInput]) -> Vec<bool> {
    accounts
        .iter()
        .enumerate()
        .map(|(index, account)| {
            accounts.iter().enumerate().any(|(other_index, other)| {
                other_index != index && other.identity == account.identity
            })
        })
        .collect()
}

fn window_reading(windows: &PaidWindows, window: Window) -> Option<&WindowReading> {
    match window {
        Window::FiveHour => windows.five_hour.as_ref(),
        Window::Weekly => windows.weekly.as_ref(),
        Window::Monthly => windows.monthly.as_ref(),
        Window::WeeklyFable => None,
    }
}

fn threshold_for(thresholds: EffectiveThresholds, window: Window) -> f64 {
    match window {
        Window::FiveHour => thresholds.five_hour,
        Window::Weekly => thresholds.weekly,
        Window::Monthly => thresholds.monthly,
        Window::WeeklyFable => f64::NAN,
    }
}

fn validate_thresholds(thresholds: EffectiveThresholds) -> Result<(), Refusal> {
    for window in SELECTION_WINDOWS {
        let value = threshold_for(thresholds, window);
        if !value.is_finite() || !(0.0..=100.0).contains(&value) {
            return Err(Refusal::InvalidThreshold(window));
        }
    }
    Ok(())
}

fn validate_present_usage(windows: &PaidWindows) -> Result<(), Refusal> {
    for window in SELECTION_WINDOWS {
        if let Some(reading) = window_reading(windows, window)
            && (!reading.used_percent.is_finite() || reading.used_percent < 0.0)
        {
            return Err(Refusal::InvalidUsage(window));
        }
    }
    Ok(())
}

fn base_refusal(input: &SelectionInput<'_>, account: &AccountInput) -> Option<Refusal> {
    if account.identity.harness != input.candidate.harness
        || account.identity.model != input.candidate.model
    {
        return Some(Refusal::IdentityMismatch);
    }
    if let Some(block) = account.hard_access {
        return Some(Refusal::HardAccessBlocked(block));
    }
    if let Some(block) = input.general_block {
        return Some(Refusal::GeneralBlocked(block));
    }
    if account.eligibility == AccountEligibility::Unavailable {
        return Some(Refusal::AccountUnavailable);
    }
    if account.billing == BillingEvidence::Free && account.free_blocked {
        return Some(Refusal::FreeBlocked);
    }
    if account.billing != BillingEvidence::Free && account.reserve_active {
        return Some(Refusal::ReserveActive);
    }
    if let Some(limit) = account.parallel.limit
        && account.parallel.active >= limit
    {
        return Some(Refusal::ParallelBusy {
            active: account.parallel.active,
            limit,
        });
    }
    if account.billing != BillingEvidence::Free {
        if let Err(refusal) = validate_thresholds(account.thresholds) {
            return Some(refusal);
        }
        if let Err(refusal) = validate_present_usage(&account.windows) {
            return Some(refusal);
        }
    }
    None
}

fn evaluate_paid_auto(
    account: &AccountInput,
    turn_cost: TurnCost,
    bypass_soft_threshold: bool,
) -> Result<ScoreFacts, (Refusal, Option<ScoreFacts>)> {
    if account.status != AccountStatus::Ready {
        return Err((Refusal::AccountStatus(account.status), None));
    }
    let mut margin = f64::INFINITY;
    for window in SELECTION_WINDOWS {
        let Some(reading) = window_reading(&account.windows, window) else {
            return Err((Refusal::MissingWindow(window), None));
        };
        if reading.freshness != Freshness::Fresh {
            return Err((Refusal::StaleWindow(window), None));
        }
        if reading.status != WindowStatus::Ok {
            return Err((
                Refusal::WindowStatus {
                    window,
                    status: reading.status,
                },
                None,
            ));
        }
        if reading.used_percent >= 100.0 {
            return Err((Refusal::WindowExhausted(window), None));
        }
        let threshold = threshold_for(account.thresholds, window);
        if !bypass_soft_threshold && reading.used_percent > threshold {
            return Err((Refusal::OverThreshold { window }, None));
        }
        if !bypass_soft_threshold && let ForecastVerdict::Blocked { reason } = &reading.forecast {
            return Err((
                Refusal::ForecastBlocked {
                    window,
                    reason: reason.clone(),
                },
                None,
            ));
        }
        let window_margin = threshold - reading.used_percent;
        if window_margin < margin {
            margin = window_margin;
        }
    }
    let facts = paid_score(margin, turn_cost, account.workload, account.historical_paid);
    if !bypass_soft_threshold && facts.score <= 0.0 {
        return Err((Refusal::ScoreNotPositive, Some(facts)));
    }
    Ok(facts)
}

pub(crate) fn paid_score(
    margin: f64,
    turn_cost: TurnCost,
    workload: Workload,
    historical_paid: u64,
) -> ScoreFacts {
    let unobserved = workload.unobserved_paid().saturating_add(historical_paid);
    let k = turn_cost.get();
    ScoreFacts {
        margin,
        k,
        active_paid: workload.active_paid,
        awaiting_reflection_paid: workload.awaiting_reflection_paid,
        historical_paid,
        unobserved,
        score: margin - f64::from(k) * (unobserved as f64 + 1.0),
    }
}

fn explicit_paid_block(account: &AccountInput, bypass_soft_threshold: bool) -> Option<Refusal> {
    for window in SELECTION_WINDOWS {
        let Some(reading) = window_reading(&account.windows, window) else {
            continue;
        };
        if reading.status != WindowStatus::Ok {
            return Some(Refusal::WindowStatus {
                window,
                status: reading.status,
            });
        }
        if reading.used_percent >= 100.0 {
            return Some(Refusal::WindowExhausted(window));
        }
        let threshold = threshold_for(account.thresholds, window);
        if !bypass_soft_threshold && reading.used_percent > threshold {
            return Some(Refusal::OverThreshold { window });
        }
        if !bypass_soft_threshold && let ForecastVerdict::Blocked { reason } = &reading.forecast {
            return Some(Refusal::ForecastBlocked {
                window,
                reason: reason.clone(),
            });
        }
    }
    None
}

fn facts_reason(prefix: &str, facts: &ScoreFacts) -> String {
    let history = if facts.historical_paid == 0 {
        String::new()
    } else {
        format!(", historical_paid={}", facts.historical_paid)
    };
    format!(
        "{prefix}: M={}, K={}, active={}, awaiting={}{history}, unobserved={}, score={}",
        facts.margin,
        facts.k,
        facts.active_paid,
        facts.awaiting_reflection_paid,
        facts.unobserved,
        facts.score
    )
}

fn refusal_reason(refusal: &Refusal) -> String {
    format!("refused: {refusal:?}")
}

fn refused_decision(
    account: &AccountInput,
    refusal: Refusal,
    score: Option<ScoreFacts>,
    reason: String,
) -> AccountDecision {
    AccountDecision {
        identity: account.identity.clone(),
        result: AccountResult::Refused(refusal),
        score,
        reason,
    }
}

fn select_explicit(input: &SelectionInput<'_>, target: &str) -> SelectionDecision {
    let duplicate_flags = duplicate_identity_flags(input.accounts);
    let mut accounts = Vec::with_capacity(input.accounts.len());
    let mut matched_target = false;
    let mut ambiguous_target = false;
    let mut selected: Option<(AccountIdentity, SelectionBasis)> = None;

    for (index, account) in input.accounts.iter().enumerate() {
        let target_name = account.identity.account == target;
        if target_name {
            matched_target = true;
        }
        if duplicate_flags[index] {
            if target_name
                && account.identity.harness == input.candidate.harness
                && account.identity.model == input.candidate.model
            {
                ambiguous_target = true;
            }
            let refusal = Refusal::DuplicateIdentity;
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        if !target_name {
            let refusal = Refusal::NotExplicitAccount;
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        if let Some(refusal) = base_refusal(input, account) {
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        if account.billing != BillingEvidence::Free
            && let Some(refusal) = explicit_paid_block(account, input.bypass_soft_threshold)
        {
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        let permission_refusal = match input.actor {
            Actor::Owner => None,
            Actor::Delegate {
                can_request_approval,
            } => {
                if account.permissions.delegates_allowed
                    || account.permissions.explicit_approval_granted
                {
                    None
                } else if can_request_approval {
                    Some(Refusal::ApprovalRequired)
                } else {
                    Some(Refusal::ApprovalDisallowed)
                }
            }
        };
        if let Some(refusal) = permission_refusal {
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        if selected.is_some() {
            ambiguous_target = true;
            let refusal = Refusal::DuplicateIdentity;
            let reason = refusal_reason(&refusal);
            accounts.push(refused_decision(account, refusal, None, reason));
            continue;
        }
        let basis = SelectionBasis::Explicit;
        selected = Some((account.identity.clone(), basis.clone()));
        accounts.push(AccountDecision {
            identity: account.identity.clone(),
            result: AccountResult::Selected(basis),
            score: None,
            reason: "chosen: explicit".to_owned(),
        });
    }

    let outcome = if let Some((identity, basis)) = selected {
        SelectionOutcome::Selected(SelectedAccount { identity, basis })
    } else if ambiguous_target {
        SelectionOutcome::NoMatch(NoMatchReason::AmbiguousIdentity)
    } else if !matched_target {
        SelectionOutcome::NoMatch(NoMatchReason::ExplicitAccountNotFound)
    } else {
        SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
    };
    SelectionDecision { outcome, accounts }
}

/// Общий порядок для управляемых аккаунтов и готовых профилей.
/// Меньшая идентичность побеждает при равных показаниях.
pub(crate) fn paid_preferred(
    (score, margin, id): (f64, f64, &AccountIdentity),
    (other_score, other_margin, other_id): (f64, f64, &AccountIdentity),
) -> bool {
    score
        .partial_cmp(&other_score)
        .unwrap_or(Ordering::Equal)
        .then_with(|| margin.partial_cmp(&other_margin).unwrap_or(Ordering::Equal))
        .then_with(|| other_id.cmp(id))
        == Ordering::Greater
}

pub(crate) fn free_preferred(
    candidate: (u64, &AccountIdentity),
    other: (u64, &AccountIdentity),
) -> bool {
    candidate < other
}

fn best_paid_candidate(
    accounts: &[AccountInput],
    candidates: &[(usize, ScoreFacts)],
) -> Option<(usize, ScoreFacts)> {
    let mut best: Option<(usize, ScoreFacts)> = None;
    for candidate in candidates {
        let better = match &best {
            None => true,
            Some((best_index, best_facts)) => paid_preferred(
                (
                    candidate.1.score,
                    candidate.1.margin,
                    &accounts[candidate.0].identity,
                ),
                (
                    best_facts.score,
                    best_facts.margin,
                    &accounts[*best_index].identity,
                ),
            ),
        };
        if better {
            best = Some((candidate.0, candidate.1.clone()));
        }
    }
    best
}

fn best_free_candidate(
    accounts: &[AccountInput],
    candidates: &[(usize, u64)],
) -> Option<(usize, u64)> {
    let mut best: Option<(usize, u64)> = None;
    for &(index, workload) in candidates {
        let better = match best {
            None => true,
            Some((best_index, best_workload)) => free_preferred(
                (workload, &accounts[index].identity),
                (best_workload, &accounts[best_index].identity),
            ),
        };
        if better {
            best = Some((index, workload));
        }
    }
    best
}

fn select_auto(input: &SelectionInput<'_>) -> SelectionDecision {
    let duplicate_flags = duplicate_identity_flags(input.accounts);
    let mut states = Vec::with_capacity(input.accounts.len());
    let mut paid_candidates = Vec::new();
    let mut free_candidates = Vec::new();
    let mut has_non_positive = false;

    for (index, account) in input.accounts.iter().enumerate() {
        if duplicate_flags[index] {
            let refusal = Refusal::DuplicateIdentity;
            let reason = refusal_reason(&refusal);
            states.push(AutoState::Refused {
                refusal,
                score: None,
                reason,
            });
            continue;
        }
        if let Some(refusal) = base_refusal(input, account) {
            let reason = refusal_reason(&refusal);
            states.push(AutoState::Refused {
                refusal,
                score: None,
                reason,
            });
            continue;
        }
        let permission_refusal = match input.actor {
            Actor::Owner => {
                (!account.permissions.auto_eligible).then_some(Refusal::NotAutoEligible)
            }
            Actor::Delegate { .. } => {
                if !account.permissions.auto_eligible {
                    Some(Refusal::NotAutoEligible)
                } else if !account.permissions.delegates_allowed {
                    Some(Refusal::DelegatesNotAllowed)
                } else {
                    None
                }
            }
        };
        if let Some(refusal) = permission_refusal {
            let reason = refusal_reason(&refusal);
            states.push(AutoState::Refused {
                refusal,
                score: None,
                reason,
            });
            continue;
        }
        match account.billing {
            BillingEvidence::Free => {
                let workload = account.workload.free;
                free_candidates.push((index, workload));
                states.push(AutoState::EligibleFree(workload));
            }
            BillingEvidence::Paid | BillingEvidence::Unknown => {
                match evaluate_paid_auto(account, input.turn_cost, input.bypass_soft_threshold) {
                    Ok(facts) => {
                        paid_candidates.push((index, facts.clone()));
                        states.push(AutoState::EligiblePaid(facts));
                    }
                    Err((refusal, score)) => {
                        let non_positive = refusal == Refusal::ScoreNotPositive;
                        if non_positive {
                            has_non_positive = true;
                        }
                        let reason = match (non_positive, &score) {
                            (true, Some(facts)) => facts_reason("refused", facts),
                            _ => refusal_reason(&refusal),
                        };
                        states.push(AutoState::Refused {
                            refusal,
                            score,
                            reason,
                        });
                    }
                }
            }
        }
    }

    let mixed = !paid_candidates.is_empty() && !free_candidates.is_empty();
    let best_paid = if mixed {
        None
    } else {
        best_paid_candidate(input.accounts, &paid_candidates)
    };
    let best_free = if mixed {
        None
    } else {
        best_free_candidate(input.accounts, &free_candidates)
    };

    let mut accounts = Vec::with_capacity(states.len());
    for (index, (state, account)) in states.into_iter().zip(input.accounts.iter()).enumerate() {
        let decision = match state {
            AutoState::Refused {
                refusal,
                score,
                reason,
            } => refused_decision(account, refusal, score, reason),
            AutoState::EligiblePaid(facts) => {
                if mixed {
                    refused_decision(
                        account,
                        Refusal::MixedBilling,
                        Some(facts),
                        "refused: mixed billing".to_owned(),
                    )
                } else if best_paid
                    .as_ref()
                    .is_some_and(|(winner_index, _)| *winner_index == index)
                {
                    let reason = facts_reason("chosen", &facts);
                    AccountDecision {
                        identity: account.identity.clone(),
                        result: AccountResult::Selected(SelectionBasis::AutoPaid(facts.clone())),
                        score: Some(facts),
                        reason,
                    }
                } else {
                    let reason = facts_reason("outranked", &facts);
                    refused_decision(account, Refusal::Outranked, Some(facts), reason)
                }
            }
            AutoState::EligibleFree(workload) => {
                if mixed {
                    refused_decision(
                        account,
                        Refusal::MixedBilling,
                        None,
                        "refused: mixed billing".to_owned(),
                    )
                } else if best_free
                    .as_ref()
                    .is_some_and(|(winner_index, _)| *winner_index == index)
                {
                    AccountDecision {
                        identity: account.identity.clone(),
                        result: AccountResult::Selected(SelectionBasis::AutoFree { workload }),
                        score: None,
                        reason: format!("chosen: free workload={workload}"),
                    }
                } else {
                    refused_decision(
                        account,
                        Refusal::Outranked,
                        None,
                        format!("outranked: free workload={workload}"),
                    )
                }
            }
        };
        accounts.push(decision);
    }

    let outcome = if mixed {
        SelectionOutcome::NoMatch(NoMatchReason::MixedBilling)
    } else if let Some((winner_index, winner_facts)) = best_paid {
        SelectionOutcome::Selected(SelectedAccount {
            identity: input.accounts[winner_index].identity.clone(),
            basis: SelectionBasis::AutoPaid(winner_facts),
        })
    } else if let Some((winner_index, winner_workload)) = best_free {
        SelectionOutcome::Selected(SelectedAccount {
            identity: input.accounts[winner_index].identity.clone(),
            basis: SelectionBasis::AutoFree {
                workload: winner_workload,
            },
        })
    } else {
        SelectionOutcome::NoMatch(if has_non_positive {
            NoMatchReason::NoPositiveAutoScore
        } else {
            NoMatchReason::NoEligibleAccount
        })
    };
    SelectionDecision { outcome, accounts }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HARNESS: &str = "opencode";
    const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

    fn thresholds(percent: f64) -> EffectiveThresholds {
        EffectiveThresholds {
            five_hour: percent,
            weekly: percent,
            monthly: percent,
        }
    }

    fn ok_window(used: f64) -> WindowReading {
        WindowReading {
            used_percent: used,
            freshness: Freshness::Fresh,
            status: WindowStatus::Ok,
            forecast: ForecastVerdict::NoForecast,
        }
    }

    fn with_forecast(used: f64, forecast: ForecastVerdict) -> WindowReading {
        WindowReading {
            used_percent: used,
            freshness: Freshness::Fresh,
            status: WindowStatus::Ok,
            forecast,
        }
    }

    fn windows(used: f64) -> PaidWindows {
        let reading = ok_window(used);
        PaidWindows {
            five_hour: Some(reading.clone()),
            weekly: Some(reading.clone()),
            monthly: Some(reading),
        }
    }

    fn window_mut(windows: &mut PaidWindows, window: Window) -> &mut WindowReading {
        match window {
            Window::FiveHour => windows.five_hour.as_mut().expect("five_hour window"),
            Window::Weekly => windows.weekly.as_mut().expect("weekly window"),
            Window::Monthly => windows.monthly.as_mut().expect("monthly window"),
            Window::WeeklyFable => panic!("unexpected window"),
        }
    }

    fn threshold_mut(thresholds: &mut EffectiveThresholds, window: Window) -> &mut f64 {
        match window {
            Window::FiveHour => &mut thresholds.five_hour,
            Window::Weekly => &mut thresholds.weekly,
            Window::Monthly => &mut thresholds.monthly,
            Window::WeeklyFable => panic!("unexpected window"),
        }
    }

    fn account(account: &str) -> AccountInput {
        AccountInput {
            identity: AccountIdentity {
                harness: HARNESS.to_owned(),
                model: MODEL.to_owned(),
                account: account.to_owned(),
            },
            permissions: AccountPermissions {
                auto_eligible: true,
                delegates_allowed: true,
                explicit_approval_granted: false,
            },
            eligibility: AccountEligibility::Eligible,
            hard_access: None,
            thresholds: thresholds(95.0),
            status: AccountStatus::Ready,
            windows: windows(40.0),
            billing: BillingEvidence::Paid,
            free_blocked: false,
            reserve_active: false,
            parallel: ParallelCapacity {
                active: 0,
                limit: None,
            },
            workload: Workload::default(),
            historical_paid: 0,
        }
    }

    fn input<'a>(
        actor: Actor,
        intent: AccountIntent,
        accounts: &'a [AccountInput],
    ) -> SelectionInput<'a> {
        SelectionInput {
            candidate: CandidateIdentity {
                harness: HARNESS.to_owned(),
                model: MODEL.to_owned(),
            },
            intent,
            actor,
            turn_cost: TurnCost::default(),
            general_block: None,
            bypass_soft_threshold: false,
            accounts,
        }
    }

    fn score_facts(
        margin: f64,
        k: u8,
        active_paid: u64,
        awaiting_reflection_paid: u64,
        unobserved: u64,
        score: f64,
    ) -> ScoreFacts {
        ScoreFacts {
            margin,
            k,
            active_paid,
            awaiting_reflection_paid,
            historical_paid: 0,
            unobserved,
            score,
        }
    }

    fn decision_account<'a>(decision: &'a SelectionDecision, account: &str) -> &'a AccountDecision {
        decision
            .accounts
            .iter()
            .find(|entry| entry.identity.account == account)
            .unwrap_or_else(|| panic!("missing account decision for {account}"))
    }

    fn selected_account(decision: &SelectionDecision) -> Option<&str> {
        match &decision.outcome {
            SelectionOutcome::Selected(selected) => Some(selected.identity.account.as_str()),
            _ => None,
        }
    }

    fn assert_refused(decision: &SelectionDecision, account: &str, expected: Refusal) {
        let entry = decision_account(decision, account);
        assert_eq!(entry.result, AccountResult::Refused(expected));
    }

    fn assert_selected_auto_paid(
        decision: &SelectionDecision,
        account: &str,
        expected: ScoreFacts,
    ) {
        assert_eq!(selected_account(decision), Some(account));
        let entry = decision_account(decision, account);
        assert_eq!(
            entry.result,
            AccountResult::Selected(SelectionBasis::AutoPaid(expected.clone()))
        );
        assert_eq!(entry.score, Some(expected));
    }

    #[test]
    fn absent_intent_stays_on_legacy_path() {
        let accounts = vec![account("a")];
        for actor in [
            Actor::Owner,
            Actor::Delegate {
                can_request_approval: false,
            },
        ] {
            let decision = select(&input(actor, AccountIntent::Absent, &accounts));
            assert_eq!(decision.outcome, SelectionOutcome::Legacy);
            assert!(decision.accounts.is_empty());
        }
    }

    #[test]
    fn permission_matrix_covers_owner_delegate_explicit_and_auto() {
        for (auto_eligible, delegates_allowed) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            for (actor_kind, actor) in [
                ("owner", Actor::Owner),
                (
                    "delegate",
                    Actor::Delegate {
                        can_request_approval: false,
                    },
                ),
            ] {
                for intent in [AccountIntent::Explicit("a".to_owned()), AccountIntent::Auto] {
                    let mut candidate_account = account("a");
                    candidate_account.permissions.auto_eligible = auto_eligible;
                    candidate_account.permissions.delegates_allowed = delegates_allowed;
                    let accounts = vec![candidate_account];
                    let decision = select(&input(actor, intent.clone(), &accounts));
                    let explicit = matches!(&intent, AccountIntent::Explicit(_));
                    let allowed = match (actor_kind, explicit) {
                        ("owner", true) => true,
                        ("owner", false) => auto_eligible,
                        ("delegate", true) => delegates_allowed,
                        ("delegate", false) => auto_eligible && delegates_allowed,
                        _ => unreachable!(),
                    };
                    if allowed {
                        assert_eq!(
                            selected_account(&decision),
                            Some("a"),
                            "{actor_kind} {intent:?} {auto_eligible}/{delegates_allowed}"
                        );
                        let entry = decision_account(&decision, "a");
                        if explicit {
                            assert_eq!(
                                entry.result,
                                AccountResult::Selected(SelectionBasis::Explicit)
                            );
                            assert_eq!(entry.score, None);
                        } else {
                            assert_eq!(
                                entry.result,
                                AccountResult::Selected(SelectionBasis::AutoPaid(score_facts(
                                    55.0, 5, 0, 0, 0, 50.0
                                )))
                            );
                        }
                    } else {
                        let expected_reason = match (explicit, auto_eligible, delegates_allowed) {
                            (true, _, false) => Refusal::ApprovalDisallowed,
                            (false, false, _) => Refusal::NotAutoEligible,
                            (false, true, false) => Refusal::DelegatesNotAllowed,
                            _ => unreachable!(),
                        };
                        assert_eq!(
                            decision.outcome,
                            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
                        );
                        assert_refused(&decision, "a", expected_reason);
                    }
                }
            }
        }
    }

    #[test]
    fn delegate_explicit_approval_distinguishes_required_granted_and_disallowed() {
        let mut blocked = account("a");
        blocked.permissions.auto_eligible = false;
        blocked.permissions.delegates_allowed = false;
        let accounts = vec![blocked];

        let required = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            required.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&required, "a", Refusal::ApprovalRequired);

        let disallowed = select(&input(
            Actor::Delegate {
                can_request_approval: false,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            disallowed.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&disallowed, "a", Refusal::ApprovalDisallowed);

        let mut granted_account = account("a");
        granted_account.permissions.auto_eligible = false;
        granted_account.permissions.delegates_allowed = false;
        granted_account.permissions.explicit_approval_granted = true;
        let granted_accounts = vec![granted_account];
        let granted = select(&input(
            Actor::Delegate {
                can_request_approval: false,
            },
            AccountIntent::Explicit("a".to_owned()),
            &granted_accounts,
        ));
        assert_eq!(selected_account(&granted), Some("a"));
        assert_eq!(
            decision_account(&granted, "a").result,
            AccountResult::Selected(SelectionBasis::Explicit)
        );
    }

    #[test]
    fn one_time_explicit_approval_never_consents_to_auto() {
        let mut candidate_account = account("a");
        candidate_account.permissions.auto_eligible = true;
        candidate_account.permissions.delegates_allowed = false;
        candidate_account.permissions.explicit_approval_granted = true;
        let accounts = vec![candidate_account];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Auto,
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&decision, "a", Refusal::DelegatesNotAllowed);
    }

    #[test]
    fn explicit_account_identity_is_exact_and_never_substitutes() {
        let accounts = vec![account("A"), account("a ")];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::ExplicitAccountNotFound)
        );
        assert_refused(&decision, "A", Refusal::NotExplicitAccount);
        assert_refused(&decision, "a ", Refusal::NotExplicitAccount);

        let other = vec![account("other")];
        let missing = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &other,
        ));
        assert_eq!(
            missing.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::ExplicitAccountNotFound)
        );
        assert_refused(&missing, "other", Refusal::NotExplicitAccount);
    }

    #[test]
    fn trusted_identity_must_match_candidate_exactly() {
        let mut wrong_model = account("wrong-model");
        wrong_model.identity.model = format!("{MODEL}-alias");
        let mut wrong_harness = account("wrong-harness");
        wrong_harness.identity.harness = "pi".to_owned();
        let accounts = vec![wrong_model, wrong_harness, account("exact")];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("exact"));
        assert_refused(&decision, "wrong-model", Refusal::IdentityMismatch);
        assert_refused(&decision, "wrong-harness", Refusal::IdentityMismatch);

        let mut target = account("target");
        target.identity.model = format!("{MODEL}-alias");
        let targets = vec![target];
        let explicit = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("target".to_owned()),
            &targets,
        ));
        assert_eq!(
            explicit.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&explicit, "target", Refusal::IdentityMismatch);
    }

    #[test]
    fn hard_access_general_blocks_eligibility_and_reserve_are_never_bypassed() {
        for block in [
            HardAccessBlock::AccessDenied,
            HardAccessBlock::AuthUnavailable,
            HardAccessBlock::BindingConflict,
            HardAccessBlock::ProfileUnavailable,
        ] {
            let mut blocked = account("a");
            blocked.hard_access = Some(block);
            let accounts = vec![blocked];
            for intent in [AccountIntent::Explicit("a".to_owned()), AccountIntent::Auto] {
                let decision = select(&input(Actor::Owner, intent, &accounts));
                assert_eq!(
                    decision.outcome,
                    SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
                );
                assert_refused(&decision, "a", Refusal::HardAccessBlocked(block));
            }
        }

        let eligible = vec![account("a")];
        for intent in [AccountIntent::Explicit("a".to_owned()), AccountIntent::Auto] {
            let mut blocked_input = input(Actor::Owner, intent, &eligible);
            blocked_input.general_block = Some(GeneralBlock::PolicyFiltered);
            let decision = select(&blocked_input);
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(
                &decision,
                "a",
                Refusal::GeneralBlocked(GeneralBlock::PolicyFiltered),
            );
        }

        let mut unavailable = account("a");
        unavailable.eligibility = AccountEligibility::Unavailable;
        let unavailable_accounts = vec![unavailable];
        for intent in [AccountIntent::Explicit("a".to_owned()), AccountIntent::Auto] {
            let decision = select(&input(Actor::Owner, intent, &unavailable_accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "a", Refusal::AccountUnavailable);
        }

        let mut reserved = account("a");
        reserved.reserve_active = true;
        let reserved_accounts = vec![reserved];
        for intent in [AccountIntent::Explicit("a".to_owned()), AccountIntent::Auto] {
            let decision = select(&input(Actor::Owner, intent, &reserved_accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "a", Refusal::ReserveActive);
        }
    }

    #[test]
    fn paid_auto_requires_three_fresh_ok_windows_ready_status_and_unblocked_forecast() {
        for missing in [Window::FiveHour, Window::Weekly, Window::Monthly] {
            let mut candidate_account = account("a");
            match missing {
                Window::FiveHour => candidate_account.windows.five_hour = None,
                Window::Weekly => candidate_account.windows.weekly = None,
                Window::Monthly => candidate_account.windows.monthly = None,
                Window::WeeklyFable => unreachable!(),
            }
            let accounts = vec![candidate_account];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "a", Refusal::MissingWindow(missing));
            assert_eq!(decision_account(&decision, "a").score, None);
        }

        for window in [Window::FiveHour, Window::Weekly, Window::Monthly] {
            let mut candidate_account = account("a");
            window_mut(&mut candidate_account.windows, window).freshness = Freshness::Stale;
            let accounts = vec![candidate_account];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "a", Refusal::StaleWindow(window));
        }

        for (status, expected) in [
            (
                AccountStatus::Error,
                Refusal::AccountStatus(AccountStatus::Error),
            ),
            (
                AccountStatus::Unknown,
                Refusal::AccountStatus(AccountStatus::Unknown),
            ),
        ] {
            let mut candidate_account = account("a");
            candidate_account.status = status;
            let accounts = vec![candidate_account];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_refused(&decision, "a", expected);
        }

        for window in [Window::FiveHour, Window::Weekly, Window::Monthly] {
            for status in [
                WindowStatus::RateLimited,
                WindowStatus::Exhausted,
                WindowStatus::Unknown,
            ] {
                let mut candidate_account = account("a");
                window_mut(&mut candidate_account.windows, window).status = status;
                let accounts = vec![candidate_account];
                let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
                assert_refused(&decision, "a", Refusal::WindowStatus { window, status });
                assert_eq!(decision_account(&decision, "a").score, None);
            }
        }

        let mut rate_limited = account("a");
        rate_limited.windows.five_hour = Some(WindowReading {
            used_percent: 99.0,
            freshness: Freshness::Fresh,
            status: WindowStatus::RateLimited,
            forecast: ForecastVerdict::NoForecast,
        });
        let accounts = vec![rate_limited];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "a",
            Refusal::WindowStatus {
                window: Window::FiveHour,
                status: WindowStatus::RateLimited,
            },
        );

        for used in [100.0, 100.5] {
            let mut candidate_account = account("a");
            candidate_account.windows.weekly = Some(ok_window(used));
            let accounts = vec![candidate_account];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_refused(&decision, "a", Refusal::WindowExhausted(Window::Weekly));
        }

        let reason = "weekly 72% now, projected 84% in 60 min > 80%".to_owned();
        let mut forecast_blocked = account("a");
        forecast_blocked.windows.weekly = Some(with_forecast(
            72.0,
            ForecastVerdict::Blocked {
                reason: reason.clone(),
            },
        ));
        let accounts = vec![forecast_blocked];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "a",
            Refusal::ForecastBlocked {
                window: Window::Weekly,
                reason,
            },
        );

        let accounts = vec![account("a")];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("a"));
    }

    #[test]
    fn auto_paid_uses_minimum_effective_margin_and_counts_reserve_once() {
        for (used_five, used_weekly, used_monthly, expected_margin) in [
            (85.0, 0.0, 0.0, 10.0),
            (0.0, 75.0, 0.0, 20.0),
            (0.0, 0.0, 65.0, 30.0),
        ] {
            let mut candidate_account = account("a");
            candidate_account.windows = PaidWindows {
                five_hour: Some(ok_window(used_five)),
                weekly: Some(ok_window(used_weekly)),
                monthly: Some(ok_window(used_monthly)),
            };
            let accounts = vec![candidate_account];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_selected_auto_paid(
                &decision,
                "a",
                score_facts(expected_margin, 5, 0, 0, 0, expected_margin - 5.0),
            );
        }

        let mut reserve_effective = account("a");
        reserve_effective.thresholds = EffectiveThresholds {
            five_hour: 95.0,
            weekly: 80.0,
            monthly: 95.0,
        };
        reserve_effective.windows = windows(40.24);
        let accounts = vec![reserve_effective];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_selected_auto_paid(&decision, "a", score_facts(39.76, 5, 0, 0, 0, 34.76));
    }

    #[test]
    fn missing_forecast_is_valid_cold_start_and_clear_forecast_adds_no_bonus() {
        let cold_accounts = vec![account("cold")];
        let cold = select(&input(Actor::Owner, AccountIntent::Auto, &cold_accounts));
        assert_selected_auto_paid(&cold, "cold", score_facts(55.0, 5, 0, 0, 0, 50.0));

        let mut clear = account("clear");
        clear.windows = PaidWindows {
            five_hour: Some(with_forecast(40.0, ForecastVerdict::Clear)),
            weekly: Some(with_forecast(40.0, ForecastVerdict::Clear)),
            monthly: Some(with_forecast(40.0, ForecastVerdict::Clear)),
        };
        let mut no_forecast = account("no-forecast");
        no_forecast.windows = windows(39.0);
        let accounts = vec![clear, no_forecast];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("no-forecast"));
        assert_selected_auto_paid(
            &decision,
            "no-forecast",
            score_facts(56.0, 5, 0, 0, 0, 51.0),
        );
        let clear_entry = decision_account(&decision, "clear");
        assert_eq!(
            clear_entry.result,
            AccountResult::Refused(Refusal::Outranked)
        );
        assert_eq!(clear_entry.score, Some(score_facts(55.0, 5, 0, 0, 0, 50.0)));
    }

    #[test]
    fn free_accounts_compare_by_free_workload_and_unknown_price_is_not_free() {
        let mut first = account("first");
        first.billing = BillingEvidence::Free;
        first.status = AccountStatus::Error;
        first.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        first.workload = Workload {
            active_paid: u64::MAX,
            awaiting_reflection_paid: 0,
            free: 2,
        };
        let mut second = account("second");
        second.billing = BillingEvidence::Free;
        second.status = AccountStatus::Error;
        second.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        second.workload.free = 1;
        let accounts = vec![first, second];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("second"));
        let entry = decision_account(&decision, "second");
        assert_eq!(
            entry.result,
            AccountResult::Selected(SelectionBasis::AutoFree { workload: 1 })
        );
        assert_eq!(entry.score, None);
        assert_eq!(
            decision_account(&decision, "first").result,
            AccountResult::Refused(Refusal::Outranked)
        );
        assert_eq!(decision_account(&decision, "first").score, None);

        let mut unknown = account("unknown");
        unknown.billing = BillingEvidence::Unknown;
        unknown.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        unknown.workload.free = 0;
        let mut free = account("free");
        free.billing = BillingEvidence::Free;
        free.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        free.workload.free = 5;
        let accounts = vec![unknown, free];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("free"));
        assert_refused(
            &decision,
            "unknown",
            Refusal::MissingWindow(Window::FiveHour),
        );
        assert_eq!(decision_account(&decision, "unknown").score, None);
        assert_eq!(
            decision_account(&decision, "free").result,
            AccountResult::Selected(SelectionBasis::AutoFree { workload: 5 })
        );

        let mut unknown_paid = account("unknown-paid");
        unknown_paid.billing = BillingEvidence::Unknown;
        let accounts = vec![unknown_paid];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_selected_auto_paid(
            &decision,
            "unknown-paid",
            score_facts(55.0, 5, 0, 0, 0, 50.0),
        );
    }

    #[test]
    fn parallel_capacity_blocks_best_paid_free_and_explicit_accounts() {
        let mut busy = account("busy");
        busy.parallel = ParallelCapacity {
            active: 4,
            limit: Some(4),
        };
        let mut open = account("open");
        open.parallel = ParallelCapacity {
            active: 3,
            limit: Some(4),
        };
        let accounts = vec![busy, open];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("open"));
        assert_refused(
            &decision,
            "busy",
            Refusal::ParallelBusy {
                active: 4,
                limit: 4,
            },
        );
        assert_eq!(decision_account(&decision, "busy").score, None);

        let mut explicit_busy = account("busy");
        explicit_busy.parallel = ParallelCapacity {
            active: 4,
            limit: Some(4),
        };
        let explicit = vec![explicit_busy];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("busy".to_owned()),
            &explicit,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(
            &decision,
            "busy",
            Refusal::ParallelBusy {
                active: 4,
                limit: 4,
            },
        );

        let mut busy_free = account("busy-free");
        busy_free.billing = BillingEvidence::Free;
        busy_free.workload.free = 0;
        busy_free.parallel = ParallelCapacity {
            active: 1,
            limit: Some(1),
        };
        let mut open_free = account("open-free");
        open_free.billing = BillingEvidence::Free;
        open_free.workload.free = 2;
        let free_accounts = vec![busy_free, open_free];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &free_accounts));
        assert_eq!(selected_account(&decision), Some("open-free"));
        assert_refused(
            &decision,
            "busy-free",
            Refusal::ParallelBusy {
                active: 1,
                limit: 1,
            },
        );
    }

    #[test]
    fn deterministic_tie_order_prefers_score_then_margin_then_stable_name() {
        let lower = account("a");
        let mut higher = account("b");
        higher.windows = windows(35.0);
        higher.workload.active_paid = 1;
        let accounts = vec![lower, higher];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("b"));
        assert_eq!(
            decision_account(&decision, "b").result,
            AccountResult::Selected(SelectionBasis::AutoPaid(score_facts(
                60.0, 5, 1, 0, 1, 50.0
            )))
        );
        assert_eq!(
            decision_account(&decision, "a").result,
            AccountResult::Refused(Refusal::Outranked)
        );

        let zeta = account("zeta");
        let alpha = account("alpha");
        let accounts = vec![zeta, alpha];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("alpha"));
        assert_eq!(
            decision_account(&decision, "alpha").result,
            AccountResult::Selected(SelectionBasis::AutoPaid(score_facts(
                55.0, 5, 0, 0, 0, 50.0
            )))
        );
        assert_eq!(
            decision_account(&decision, "zeta").result,
            AccountResult::Refused(Refusal::Outranked)
        );

        let mut zeta = account("zeta");
        zeta.billing = BillingEvidence::Free;
        zeta.workload.free = 1;
        let mut alpha = account("alpha");
        alpha.billing = BillingEvidence::Free;
        alpha.workload.free = 1;
        let free_accounts = vec![zeta, alpha];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &free_accounts));
        assert_eq!(selected_account(&decision), Some("alpha"));
        assert_eq!(
            decision_account(&decision, "alpha").result,
            AccountResult::Selected(SelectionBasis::AutoFree { workload: 1 })
        );
        assert_eq!(
            decision_account(&decision, "zeta").result,
            AccountResult::Refused(Refusal::Outranked)
        );
    }

    #[test]
    fn turn_cost_defaults_to_five_and_accepts_only_integer_zero_to_hundred() {
        assert_eq!(TurnCost::default().get(), 5);
        for valid in [0, 1, 50, 100] {
            assert_eq!(
                TurnCost::new(valid).expect("valid turn cost").get(),
                valid as u8
            );
        }
        for invalid in [-1, 101, 1000] {
            assert!(TurnCost::new(invalid).is_err());
        }
        let accounts = vec![account("a")];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(
            decision_account(&decision, "a").score,
            Some(score_facts(55.0, 5, 0, 0, 0, 50.0))
        );
    }

    #[test]
    fn turn_cost_requires_strictly_positive_score_at_zero_and_distinguishes_five_from_six() {
        let mut at_limit = account("at-limit");
        at_limit.windows = windows(95.0);
        let accounts = vec![at_limit];
        let mut request = input(Actor::Owner, AccountIntent::Auto, &accounts);
        request.turn_cost = TurnCost::new(0).expect("zero turn cost");
        let decision = select(&request);
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoPositiveAutoScore)
        );
        assert_refused(&decision, "at-limit", Refusal::ScoreNotPositive);
        assert_eq!(
            decision_account(&decision, "at-limit").score,
            Some(score_facts(0.0, 0, 0, 0, 0, 0.0))
        );

        let mut above = account("above");
        above.windows = windows(94.5);
        let above_accounts = vec![above];
        let mut request = input(Actor::Owner, AccountIntent::Auto, &above_accounts);
        request.turn_cost = TurnCost::new(0).expect("zero turn cost");
        let decision = select(&request);
        assert_selected_auto_paid(&decision, "above", score_facts(0.5, 0, 0, 0, 0, 0.5));

        let mut five = account("five");
        five.windows = windows(90.0);
        let mut six = account("six");
        six.windows = windows(89.0);
        let accounts = vec![five, six];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("six"));
        assert_refused(&decision, "five", Refusal::ScoreNotPositive);
        assert_eq!(
            decision_account(&decision, "five").score,
            Some(score_facts(5.0, 5, 0, 0, 0, 0.0))
        );
        assert_eq!(
            decision_account(&decision, "five").reason,
            "refused: M=5, K=5, active=0, awaiting=0, unobserved=0, score=0"
        );
        assert_selected_auto_paid(&decision, "six", score_facts(6.0, 5, 0, 0, 0, 1.0));
    }

    #[test]
    fn fractional_effective_thresholds_keep_fractional_margin_and_score() {
        let mut candidate_account = account("a");
        candidate_account.thresholds = EffectiveThresholds {
            five_hour: 95.5,
            weekly: 80.75,
            monthly: 95.5,
        };
        candidate_account.windows = windows(40.25);
        let accounts = vec![candidate_account];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_selected_auto_paid(&decision, "a", score_facts(40.5, 5, 0, 0, 0, 35.5));
        assert_eq!(
            decision_account(&decision, "a").reason,
            "chosen: M=40.5, K=5, active=0, awaiting=0, unobserved=0, score=35.5"
        );
    }

    #[test]
    fn extreme_workloads_do_not_overflow_score_arithmetic() {
        let mut extreme = account("extreme");
        extreme.windows = windows(0.0);
        extreme.workload.active_paid = u64::MAX;
        let extreme_accounts = vec![extreme.clone()];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &extreme_accounts));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoPositiveAutoScore)
        );
        assert_refused(&decision, "extreme", Refusal::ScoreNotPositive);
        let facts = decision_account(&decision, "extreme")
            .score
            .as_ref()
            .expect("score facts for extreme workload");
        assert_eq!(facts.margin, 95.0);
        assert_eq!(facts.k, 5);
        assert_eq!(facts.unobserved, u64::MAX);
        assert!(facts.score < 0.0);

        let mut normal = account("normal");
        normal.windows = windows(89.0);
        let mixed_accounts = vec![extreme, normal];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &mixed_accounts));
        assert_eq!(selected_account(&decision), Some("normal"));
        assert_selected_auto_paid(&decision, "normal", score_facts(6.0, 5, 0, 0, 0, 1.0));
        assert_refused(&decision, "extreme", Refusal::ScoreNotPositive);
        let facts = decision_account(&decision, "extreme")
            .score
            .as_ref()
            .expect("score facts for extreme workload");
        assert_eq!(facts.unobserved, u64::MAX);
        assert!(facts.score < 0.0);
    }

    fn run_reservations(accounts: &mut [AccountInput], runs: usize) -> Vec<Option<String>> {
        let mut choices = Vec::with_capacity(runs);
        for _ in 0..runs {
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, accounts));
            match &decision.outcome {
                SelectionOutcome::Selected(selected) => {
                    let name = selected.identity.account.clone();
                    choices.push(Some(name.clone()));
                    let chosen = accounts
                        .iter_mut()
                        .find(|account| account.identity.account == name)
                        .expect("chosen account input");
                    chosen.workload.active_paid += 1;
                }
                _ => choices.push(None),
            }
        }
        choices
    }

    #[test]
    fn sequential_reservations_follow_ratio_examples() {
        for (used_a, used_b, expected, expected_counts) in [
            (
                40.0,
                38.0,
                vec![Some("b"), Some("a"), Some("b"), Some("a"), Some("b")],
                (2, 3),
            ),
            (
                40.0,
                34.0,
                vec![Some("b"), Some("b"), Some("a"), Some("b"), Some("a")],
                (2, 3),
            ),
            (
                40.0,
                8.0,
                vec![Some("b"), Some("b"), Some("b"), Some("b"), Some("b")],
                (0, 5),
            ),
        ] {
            let mut a = account("a");
            a.windows = windows(used_a);
            let mut b = account("b");
            b.windows = windows(used_b);
            let mut accounts = vec![a, b];
            let choices = run_reservations(&mut accounts, 5);
            let chosen: Vec<Option<&str>> =
                choices.iter().map(|choice| choice.as_deref()).collect();
            assert_eq!(chosen, expected, "used={used_a}/{used_b}");
            let chosen_a = choices
                .iter()
                .filter(|choice| choice.as_deref() == Some("a"))
                .count() as u64;
            let chosen_b = choices
                .iter()
                .filter(|choice| choice.as_deref() == Some("b"))
                .count() as u64;
            assert_eq!((chosen_a, chosen_b), expected_counts);
            assert_eq!(accounts[0].workload.active_paid, chosen_a);
            assert_eq!(accounts[1].workload.active_paid, chosen_b);
        }

        let mut a = account("a");
        a.thresholds = thresholds(20.0);
        a.windows = windows(12.0);
        let mut b = account("b");
        b.thresholds = thresholds(20.0);
        b.windows = windows(18.0);
        let mut accounts = vec![a, b];
        let choices = run_reservations(&mut accounts, 2);
        let chosen: Vec<Option<&str>> = choices.iter().map(|choice| choice.as_deref()).collect();
        assert_eq!(chosen, vec![Some("a"), None]);
        assert_eq!(accounts[0].workload.active_paid, 1);
        assert_eq!(accounts[1].workload.active_paid, 0);
    }

    #[test]
    fn explicit_selection_has_no_turn_buffer_and_respects_known_blocks() {
        let mut explicit = account("a");
        explicit.windows = windows(90.0);
        explicit.workload = Workload {
            active_paid: 10,
            awaiting_reflection_paid: 5,
            free: 0,
        };
        let accounts = vec![explicit];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(selected_account(&decision), Some("a"));
        let entry = decision_account(&decision, "a");
        assert_eq!(
            entry.result,
            AccountResult::Selected(SelectionBasis::Explicit)
        );
        assert_eq!(entry.score, None);
        assert_eq!(entry.reason, "chosen: explicit");

        let mut unknown_data = account("a");
        unknown_data.status = AccountStatus::Error;
        unknown_data.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        let accounts = vec![unknown_data];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(selected_account(&decision), Some("a"));
        assert_eq!(
            decision_account(&decision, "a").result,
            AccountResult::Selected(SelectionBasis::Explicit)
        );

        let mut stale_ok = account("a");
        window_mut(&mut stale_ok.windows, Window::Weekly).freshness = Freshness::Stale;
        let accounts = vec![stale_ok];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(selected_account(&decision), Some("a"));

        let mut over = account("a");
        over.windows = windows(96.0);
        let accounts = vec![over];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::FiveHour,
            },
        );

        let mut stale_over = account("a");
        stale_over.windows = windows(96.0);
        for window in [Window::FiveHour, Window::Weekly, Window::Monthly] {
            window_mut(&mut stale_over.windows, window).freshness = Freshness::Stale;
        }
        let accounts = vec![stale_over];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::FiveHour,
            },
        );

        let mut rate_limited = account("a");
        window_mut(&mut rate_limited.windows, Window::Weekly).status = WindowStatus::RateLimited;
        let accounts = vec![rate_limited];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::WindowStatus {
                window: Window::Weekly,
                status: WindowStatus::RateLimited,
            },
        );

        let mut exhausted = account("a");
        exhausted.windows = windows(100.0);
        let accounts = vec![exhausted];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&decision, "a", Refusal::WindowExhausted(Window::FiveHour));
    }

    #[test]
    fn sequential_reservations_use_margin_ratio_examples() {
        for (margin_a, margin_b, expected, expected_counts) in [
            (
                40.0,
                38.0,
                vec![Some("a"), Some("b"), Some("a"), Some("b"), Some("a")],
                (3, 2),
            ),
            (
                40.0,
                34.0,
                vec![Some("a"), Some("a"), Some("b"), Some("a"), Some("b")],
                (3, 2),
            ),
            (
                40.0,
                8.0,
                vec![Some("a"), Some("a"), Some("a"), Some("a"), Some("a")],
                (5, 0),
            ),
        ] {
            let mut a = account("a");
            a.thresholds = thresholds(100.0);
            a.windows = windows(100.0 - margin_a);
            let mut b = account("b");
            b.thresholds = thresholds(100.0);
            b.windows = windows(100.0 - margin_b);
            let mut accounts = vec![a, b];
            let choices = run_reservations(&mut accounts, 5);
            let chosen: Vec<Option<&str>> =
                choices.iter().map(|choice| choice.as_deref()).collect();
            assert_eq!(chosen, expected, "margins={margin_a}/{margin_b}");
            let chosen_a = choices
                .iter()
                .filter(|choice| choice.as_deref() == Some("a"))
                .count() as u64;
            let chosen_b = choices
                .iter()
                .filter(|choice| choice.as_deref() == Some("b"))
                .count() as u64;
            assert_eq!((chosen_a, chosen_b), expected_counts);
            assert_eq!(accounts[0].workload.active_paid, chosen_a);
            assert_eq!(accounts[1].workload.active_paid, chosen_b);
        }

        let mut a = account("a");
        a.thresholds = thresholds(20.0);
        a.windows = windows(12.0);
        let mut b = account("b");
        b.thresholds = thresholds(20.0);
        b.windows = windows(18.0);
        let mut accounts = vec![a, b];
        let choices = run_reservations(&mut accounts, 2);
        let chosen: Vec<Option<&str>> = choices.iter().map(|choice| choice.as_deref()).collect();
        assert_eq!(chosen, vec![Some("a"), None]);
        assert_eq!(accounts[0].workload.active_paid, 1);
        assert_eq!(accounts[1].workload.active_paid, 0);
    }

    #[test]
    fn updated_snapshots_and_tighter_windows_change_winner() {
        let mut a = account("a");
        a.windows = windows(70.0);
        let mut b = account("b");
        b.windows = windows(30.0);
        let mut accounts = vec![a, b];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("b"));
        assert_selected_auto_paid(&decision, "b", score_facts(65.0, 5, 0, 0, 0, 60.0));
        assert_refused(&decision, "a", Refusal::Outranked);

        accounts[1].windows = windows(75.0);
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("a"));
        assert_selected_auto_paid(&decision, "a", score_facts(25.0, 5, 0, 0, 0, 20.0));
        assert_refused(&decision, "b", Refusal::Outranked);
        assert_eq!(
            decision_account(&decision, "b").score,
            Some(score_facts(20.0, 5, 0, 0, 0, 15.0))
        );

        let mut a = account("a");
        a.windows = PaidWindows {
            five_hour: Some(ok_window(85.0)),
            weekly: Some(ok_window(30.0)),
            monthly: Some(ok_window(30.0)),
        };
        let mut b = account("b");
        b.windows = PaidWindows {
            five_hour: Some(ok_window(20.0)),
            weekly: Some(ok_window(50.0)),
            monthly: Some(ok_window(50.0)),
        };
        let accounts = vec![a, b];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("b"));
        assert_selected_auto_paid(&decision, "b", score_facts(45.0, 5, 0, 0, 0, 40.0));
        assert_eq!(
            decision_account(&decision, "a").score,
            Some(score_facts(10.0, 5, 0, 0, 0, 5.0))
        );
    }

    #[test]
    fn equal_score_ties_follow_margin_and_name_independent_of_order() {
        let lower = account("a");
        let mut higher = account("b");
        higher.windows = windows(35.0);
        higher.workload.active_paid = 1;
        for accounts in [
            vec![lower.clone(), higher.clone()],
            vec![higher.clone(), lower.clone()],
        ] {
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(selected_account(&decision), Some("b"));
            assert_eq!(
                decision_account(&decision, "b").result,
                AccountResult::Selected(SelectionBasis::AutoPaid(score_facts(
                    60.0, 5, 1, 0, 1, 50.0
                )))
            );
            assert_refused(&decision, "a", Refusal::Outranked);
        }

        let alpha = account("alpha");
        let zeta = account("zeta");
        for accounts in [
            vec![zeta.clone(), alpha.clone()],
            vec![alpha.clone(), zeta.clone()],
        ] {
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(selected_account(&decision), Some("alpha"));
            assert_eq!(
                decision_account(&decision, "alpha").result,
                AccountResult::Selected(SelectionBasis::AutoPaid(score_facts(
                    55.0, 5, 0, 0, 0, 50.0
                )))
            );
            assert_refused(&decision, "zeta", Refusal::Outranked);
        }
    }

    #[test]
    fn free_accounts_skip_paid_limits_and_reserve_but_keep_other_checks() {
        let mut open = account("open");
        open.billing = BillingEvidence::Free;
        open.status = AccountStatus::Error;
        open.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        open.reserve_active = true;
        open.workload.free = 3;
        let open_accounts = vec![open];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &open_accounts));
        assert_eq!(selected_account(&decision), Some("open"));
        assert_eq!(
            decision_account(&decision, "open").result,
            AccountResult::Selected(SelectionBasis::AutoFree { workload: 3 })
        );
        assert_eq!(decision_account(&decision, "open").score, None);

        let mut blocked = account("blocked");
        blocked.billing = BillingEvidence::Free;
        blocked.free_blocked = true;
        let blocked_accounts = vec![blocked];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &blocked_accounts));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&decision, "blocked", Refusal::FreeBlocked);

        let mut no_access = account("no-access");
        no_access.billing = BillingEvidence::Free;
        no_access.hard_access = Some(HardAccessBlock::AuthUnavailable);
        let no_access_accounts = vec![no_access];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Auto,
            &no_access_accounts,
        ));
        assert_refused(
            &decision,
            "no-access",
            Refusal::HardAccessBlocked(HardAccessBlock::AuthUnavailable),
        );

        let mut general = account("general");
        general.billing = BillingEvidence::Free;
        let general_accounts = vec![general];
        let mut general_input = input(Actor::Owner, AccountIntent::Auto, &general_accounts);
        general_input.general_block = Some(GeneralBlock::PolicyFiltered);
        let decision = select(&general_input);
        assert_refused(
            &decision,
            "general",
            Refusal::GeneralBlocked(GeneralBlock::PolicyFiltered),
        );

        let mut unavailable = account("unavailable");
        unavailable.billing = BillingEvidence::Free;
        unavailable.eligibility = AccountEligibility::Unavailable;
        let unavailable_accounts = vec![unavailable];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Auto,
            &unavailable_accounts,
        ));
        assert_refused(&decision, "unavailable", Refusal::AccountUnavailable);

        let mut wrong_model = account("wrong-model");
        wrong_model.billing = BillingEvidence::Free;
        wrong_model.identity.model = format!("{MODEL}-alias");
        let wrong_model_accounts = vec![wrong_model];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Auto,
            &wrong_model_accounts,
        ));
        assert_refused(&decision, "wrong-model", Refusal::IdentityMismatch);

        let mut no_auto = account("no-auto");
        no_auto.billing = BillingEvidence::Free;
        no_auto.permissions.auto_eligible = false;
        let no_auto_accounts = vec![no_auto];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &no_auto_accounts));
        assert_refused(&decision, "no-auto", Refusal::NotAutoEligible);

        let mut busy = account("busy");
        busy.billing = BillingEvidence::Free;
        busy.parallel = ParallelCapacity {
            active: 1,
            limit: Some(1),
        };
        let busy_accounts = vec![busy];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &busy_accounts));
        assert_refused(
            &decision,
            "busy",
            Refusal::ParallelBusy {
                active: 1,
                limit: 1,
            },
        );

        let mut explicit_free = account("explicit-free");
        explicit_free.billing = BillingEvidence::Free;
        explicit_free.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        explicit_free.reserve_active = true;
        let explicit_accounts = vec![explicit_free];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("explicit-free".to_owned()),
            &explicit_accounts,
        ));
        assert_eq!(selected_account(&decision), Some("explicit-free"));
        assert_eq!(
            decision_account(&decision, "explicit-free").result,
            AccountResult::Selected(SelectionBasis::Explicit)
        );
    }

    #[test]
    fn free_ignores_invalid_or_unusable_paid_values() {
        for value in [f64::NAN, -1.0] {
            let mut automatic = account("automatic");
            automatic.billing = BillingEvidence::Free;
            automatic.workload.free = 2;
            window_mut(&mut automatic.windows, Window::Weekly).used_percent = value;
            let accounts = vec![automatic];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(selected_account(&decision), Some("automatic"));
            assert_eq!(
                decision_account(&decision, "automatic").result,
                AccountResult::Selected(SelectionBasis::AutoFree { workload: 2 })
            );

            let mut explicit = account("explicit");
            explicit.billing = BillingEvidence::Free;
            window_mut(&mut explicit.windows, Window::Monthly).used_percent = value;
            let accounts = vec![explicit];
            let decision = select(&input(
                Actor::Owner,
                AccountIntent::Explicit("explicit".to_owned()),
                &accounts,
            ));
            assert_eq!(selected_account(&decision), Some("explicit"));
            assert_eq!(
                decision_account(&decision, "explicit").result,
                AccountResult::Selected(SelectionBasis::Explicit)
            );
        }

        for value in [f64::NAN, -1.0, 101.0] {
            let mut automatic = account("automatic");
            automatic.billing = BillingEvidence::Free;
            automatic.workload.free = 1;
            *threshold_mut(&mut automatic.thresholds, Window::Weekly) = value;
            let accounts = vec![automatic];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(selected_account(&decision), Some("automatic"));
            assert_eq!(
                decision_account(&decision, "automatic").result,
                AccountResult::Selected(SelectionBasis::AutoFree { workload: 1 })
            );

            let mut explicit = account("explicit");
            explicit.billing = BillingEvidence::Free;
            *threshold_mut(&mut explicit.thresholds, Window::Monthly) = value;
            let accounts = vec![explicit];
            let decision = select(&input(
                Actor::Owner,
                AccountIntent::Explicit("explicit".to_owned()),
                &accounts,
            ));
            assert_eq!(selected_account(&decision), Some("explicit"));
            assert_eq!(
                decision_account(&decision, "explicit").result,
                AccountResult::Selected(SelectionBasis::Explicit)
            );
        }
    }

    #[test]
    fn free_invalid_paid_data_keeps_gates_and_unknown_still_validates() {
        let mut hard = account("hard");
        hard.billing = BillingEvidence::Free;
        hard.hard_access = Some(HardAccessBlock::BindingConflict);
        window_mut(&mut hard.windows, Window::FiveHour).used_percent = f64::NAN;
        let accounts = vec![hard];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "hard",
            Refusal::HardAccessBlocked(HardAccessBlock::BindingConflict),
        );

        let mut denied = account("denied");
        denied.billing = BillingEvidence::Free;
        denied.free_blocked = true;
        window_mut(&mut denied.windows, Window::FiveHour).used_percent = -1.0;
        let accounts = vec![denied];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(&decision, "denied", Refusal::FreeBlocked);

        let mut busy = account("busy");
        busy.billing = BillingEvidence::Free;
        busy.parallel = ParallelCapacity {
            active: 3,
            limit: Some(3),
        };
        *threshold_mut(&mut busy.thresholds, Window::Weekly) = f64::NAN;
        let accounts = vec![busy];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "busy",
            Refusal::ParallelBusy {
                active: 3,
                limit: 3,
            },
        );

        let mut general = account("general");
        general.billing = BillingEvidence::Free;
        window_mut(&mut general.windows, Window::FiveHour).used_percent = f64::NAN;
        let general_accounts = vec![general];
        let mut general_input = input(Actor::Owner, AccountIntent::Auto, &general_accounts);
        general_input.general_block = Some(GeneralBlock::PolicyFiltered);
        let decision = select(&general_input);
        assert_refused(
            &decision,
            "general",
            Refusal::GeneralBlocked(GeneralBlock::PolicyFiltered),
        );

        let mut unknown_usage = account("unknown-usage");
        unknown_usage.billing = BillingEvidence::Unknown;
        window_mut(&mut unknown_usage.windows, Window::FiveHour).used_percent = f64::NAN;
        let accounts = vec![unknown_usage];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "unknown-usage",
            Refusal::InvalidUsage(Window::FiveHour),
        );

        let mut unknown_threshold = account("unknown-threshold");
        unknown_threshold.billing = BillingEvidence::Unknown;
        *threshold_mut(&mut unknown_threshold.thresholds, Window::Weekly) = -1.0;
        let accounts = vec![unknown_threshold];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_refused(
            &decision,
            "unknown-threshold",
            Refusal::InvalidThreshold(Window::Weekly),
        );

        let mut unknown_explicit = account("unknown-explicit");
        unknown_explicit.billing = BillingEvidence::Unknown;
        window_mut(&mut unknown_explicit.windows, Window::FiveHour).used_percent = -0.5;
        let accounts = vec![unknown_explicit];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("unknown-explicit".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "unknown-explicit",
            Refusal::InvalidUsage(Window::FiveHour),
        );
    }

    #[test]
    fn unknown_billing_uses_paid_rules_without_free_exemption() {
        let mut reserve = account("reserve");
        reserve.billing = BillingEvidence::Unknown;
        reserve.reserve_active = true;
        let reserve_accounts = vec![reserve];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &reserve_accounts));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&decision, "reserve", Refusal::ReserveActive);

        let mut missing = account("missing");
        missing.billing = BillingEvidence::Unknown;
        missing.windows = PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        };
        let missing_accounts = vec![missing];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &missing_accounts));
        assert_refused(
            &decision,
            "missing",
            Refusal::MissingWindow(Window::FiveHour),
        );

        let mut over = account("over");
        over.billing = BillingEvidence::Unknown;
        over.windows.weekly = Some(ok_window(96.0));
        let over_accounts = vec![over];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &over_accounts));
        assert_refused(
            &decision,
            "over",
            Refusal::OverThreshold {
                window: Window::Weekly,
            },
        );
    }

    #[test]
    fn mixed_eligible_free_and_paid_accounts_fail_closed() {
        let mut free = account("free");
        free.billing = BillingEvidence::Free;
        let paid = account("paid");
        for accounts in [
            vec![free.clone(), paid.clone()],
            vec![paid.clone(), free.clone()],
        ] {
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::MixedBilling)
            );
            assert_refused(&decision, "free", Refusal::MixedBilling);
            assert_refused(&decision, "paid", Refusal::MixedBilling);
            assert_eq!(selected_account(&decision), None);
        }

        let mut unknown = account("unknown");
        unknown.billing = BillingEvidence::Unknown;
        let accounts = vec![free.clone(), unknown];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::MixedBilling)
        );
        assert_refused(&decision, "free", Refusal::MixedBilling);
        assert_refused(&decision, "unknown", Refusal::MixedBilling);

        let mut blocked_paid = account("blocked-paid");
        blocked_paid.status = AccountStatus::Error;
        let accounts = vec![free.clone(), blocked_paid];
        let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
        assert_eq!(selected_account(&decision), Some("free"));
        assert_refused(
            &decision,
            "blocked-paid",
            Refusal::AccountStatus(AccountStatus::Error),
        );
    }

    #[test]
    fn duplicate_exact_identities_fail_closed() {
        let duplicate_a = account("a");
        let mut other_a = account("a");
        other_a.windows = windows(10.0);
        let duplicate_accounts = vec![duplicate_a.clone(), other_a];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &duplicate_accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::AmbiguousIdentity)
        );
        assert_eq!(decision.accounts.len(), 2);
        assert!(
            decision
                .accounts
                .iter()
                .all(|entry| entry.result == AccountResult::Refused(Refusal::DuplicateIdentity))
        );

        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Auto,
            &duplicate_accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_eq!(decision.accounts.len(), 2);
        assert!(
            decision
                .accounts
                .iter()
                .all(|entry| entry.result == AccountResult::Refused(Refusal::DuplicateIdentity))
        );

        let mut unique = account("b");
        unique.billing = BillingEvidence::Free;
        unique.workload.free = 1;
        assert_eq!(duplicate_accounts.len(), 2);
        assert_ne!(duplicate_accounts[0].windows, duplicate_accounts[1].windows);
        for accounts in [
            vec![
                unique.clone(),
                duplicate_accounts[0].clone(),
                duplicate_accounts[1].clone(),
            ],
            vec![
                duplicate_accounts[0].clone(),
                unique.clone(),
                duplicate_accounts[1].clone(),
            ],
            vec![
                duplicate_accounts[0].clone(),
                duplicate_accounts[1].clone(),
                unique.clone(),
            ],
        ] {
            assert_eq!(accounts.len(), 3);
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(decision.accounts.len(), 3);
            assert_eq!(selected_account(&decision), Some("b"));
            assert_eq!(
                decision_account(&decision, "b").result,
                AccountResult::Selected(SelectionBasis::AutoFree { workload: 1 })
            );
            let duplicated: Vec<_> = decision
                .accounts
                .iter()
                .filter(|entry| entry.identity.account == "a")
                .collect();
            assert_eq!(duplicated.len(), 2);
            assert!(
                duplicated
                    .iter()
                    .all(|entry| entry.result == AccountResult::Refused(Refusal::DuplicateIdentity))
            );
        }
    }

    #[test]
    fn malformed_percentages_and_thresholds_are_rejected() {
        for (window, value) in [
            (Window::FiveHour, f64::NAN),
            (Window::Weekly, f64::INFINITY),
            (Window::Monthly, f64::NEG_INFINITY),
            (Window::FiveHour, -0.5),
        ] {
            let mut bad = account("bad");
            window_mut(&mut bad.windows, window).used_percent = value;
            let accounts = vec![bad];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "bad", Refusal::InvalidUsage(window));
            assert_eq!(decision_account(&decision, "bad").score, None);
        }

        for (window, value) in [
            (Window::FiveHour, f64::NAN),
            (Window::Weekly, f64::INFINITY),
            (Window::Monthly, f64::NEG_INFINITY),
            (Window::FiveHour, -1.0),
            (Window::Weekly, 100.5),
        ] {
            let mut bad = account("bad");
            *threshold_mut(&mut bad.thresholds, window) = value;
            let accounts = vec![bad];
            let decision = select(&input(Actor::Owner, AccountIntent::Auto, &accounts));
            assert_eq!(
                decision.outcome,
                SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
            );
            assert_refused(&decision, "bad", Refusal::InvalidThreshold(window));
            assert_eq!(decision_account(&decision, "bad").score, None);
        }

        let mut explicit_bad = account("explicit-bad");
        window_mut(&mut explicit_bad.windows, Window::FiveHour).used_percent = f64::NAN;
        let accounts = vec![explicit_bad];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("explicit-bad".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(
            &decision,
            "explicit-bad",
            Refusal::InvalidUsage(Window::FiveHour),
        );
    }

    #[test]
    fn explicit_choice_still_honors_known_blocks_in_other_windows() {
        let mut missing_and_over = account("a");
        missing_and_over.windows.five_hour = None;
        missing_and_over.windows.weekly = Some(ok_window(96.0));
        let accounts = vec![missing_and_over];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::Weekly,
            },
        );

        let mut stale_and_exhausted = account("a");
        window_mut(&mut stale_and_exhausted.windows, Window::FiveHour).freshness = Freshness::Stale;
        stale_and_exhausted.windows.monthly = Some(ok_window(100.0));
        let accounts = vec![stale_and_exhausted];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(&decision, "a", Refusal::WindowExhausted(Window::Monthly));

        let mut missing_and_limited = account("a");
        missing_and_limited.windows.five_hour = None;
        window_mut(&mut missing_and_limited.windows, Window::Weekly).status =
            WindowStatus::RateLimited;
        let accounts = vec![missing_and_limited];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::WindowStatus {
                window: Window::Weekly,
                status: WindowStatus::RateLimited,
            },
        );

        let reason = "weekly 72% now, projected 84% in 60 min > 80%".to_owned();
        let mut missing_and_forecast = account("a");
        missing_and_forecast.windows.five_hour = None;
        missing_and_forecast.windows.weekly = Some(with_forecast(
            72.0,
            ForecastVerdict::Blocked {
                reason: reason.clone(),
            },
        ));
        let accounts = vec![missing_and_forecast];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::ForecastBlocked {
                window: Window::Weekly,
                reason,
            },
        );

        let mut error_with_known = account("a");
        error_with_known.status = AccountStatus::Error;
        error_with_known.windows.five_hour = None;
        error_with_known.windows.weekly = Some(ok_window(96.0));
        let accounts = vec![error_with_known];
        let decision = select(&input(
            Actor::Owner,
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::Weekly,
            },
        );
    }

    #[test]
    fn approval_never_overrides_blocks_and_is_offered_only_when_checks_pass() {
        let mut blocked_access = account("a");
        blocked_access.permissions.delegates_allowed = false;
        blocked_access.hard_access = Some(HardAccessBlock::AuthUnavailable);
        let accounts = vec![blocked_access];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::HardAccessBlocked(HardAccessBlock::AuthUnavailable),
        );

        let mut blocked_over = account("a");
        blocked_over.permissions.delegates_allowed = false;
        blocked_over.windows.weekly = Some(ok_window(96.0));
        let accounts = vec![blocked_over];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::Weekly,
            },
        );

        let mut blocked_busy = account("a");
        blocked_busy.permissions.delegates_allowed = false;
        blocked_busy.parallel = ParallelCapacity {
            active: 2,
            limit: Some(2),
        };
        let accounts = vec![blocked_busy];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::ParallelBusy {
                active: 2,
                limit: 2,
            },
        );

        let mut generic_block = account("a");
        generic_block.permissions.delegates_allowed = false;
        let generic_accounts = vec![generic_block];
        let mut generic_input = input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &generic_accounts,
        );
        generic_input.general_block = Some(GeneralBlock::PolicyFiltered);
        let decision = select(&generic_input);
        assert_refused(
            &decision,
            "a",
            Refusal::GeneralBlocked(GeneralBlock::PolicyFiltered),
        );

        let mut reserved = account("a");
        reserved.permissions.delegates_allowed = false;
        reserved.reserve_active = true;
        let accounts = vec![reserved];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(&decision, "a", Refusal::ReserveActive);

        let mut unavailable = account("a");
        unavailable.permissions.delegates_allowed = false;
        unavailable.eligibility = AccountEligibility::Unavailable;
        let accounts = vec![unavailable];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(&decision, "a", Refusal::AccountUnavailable);

        let mut malformed = account("a");
        malformed.permissions.delegates_allowed = false;
        *threshold_mut(&mut malformed.thresholds, Window::FiveHour) = f64::NAN;
        let accounts = vec![malformed];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(&decision, "a", Refusal::InvalidThreshold(Window::FiveHour));

        let mut required = account("a");
        required.permissions.delegates_allowed = false;
        let accounts = vec![required];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: true,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(&decision, "a", Refusal::ApprovalRequired);
        assert_eq!(selected_account(&decision), None);
        assert_eq!(decision_account(&decision, "a").score, None);

        let mut granted_hard_blocked = account("a");
        granted_hard_blocked.permissions.delegates_allowed = false;
        granted_hard_blocked.permissions.explicit_approval_granted = true;
        granted_hard_blocked.hard_access = Some(HardAccessBlock::AccessDenied);
        let accounts = vec![granted_hard_blocked];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: false,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_eq!(
            decision.outcome,
            SelectionOutcome::NoMatch(NoMatchReason::NoEligibleAccount)
        );
        assert_refused(
            &decision,
            "a",
            Refusal::HardAccessBlocked(HardAccessBlock::AccessDenied),
        );
        assert_eq!(selected_account(&decision), None);

        let mut granted_over = account("a");
        granted_over.permissions.delegates_allowed = false;
        granted_over.permissions.explicit_approval_granted = true;
        granted_over.windows = windows(96.0);
        let accounts = vec![granted_over];
        let decision = select(&input(
            Actor::Delegate {
                can_request_approval: false,
            },
            AccountIntent::Explicit("a".to_owned()),
            &accounts,
        ));
        assert_refused(
            &decision,
            "a",
            Refusal::OverThreshold {
                window: Window::FiveHour,
            },
        );
    }
}
