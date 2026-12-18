//! Чистый определитель общей квоты: по снимку владельца решает, какую пару
//! подписка + учётная запись тратит харнесс и полностью разрешённая модель.
//!
//! Источник и потребитель разделены: `sources` — пары, которые реально предлагают
//! машины владельца, а `harnesses` — потребители (машина, харнесс, метка и каталог).
//! Здесь нет запросов к базе, чтения секретов и доверия к учётным данным: только
//! снимок и правила. Старые правила харнесса без подписки не расширяются.

use std::collections::{BTreeMap, BTreeSet};

use crate::subscription_registry;
use uuid::Uuid;

/// Ключ пары общей квоты: подписка реестра и её метка учётной записи.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QuotaPair {
    pub subscription: String,
    pub account: String,
}

impl QuotaPair {
    pub fn new(
        subscription: impl Into<String>,
        account: impl Into<String>,
    ) -> Result<Self, QuotaIdentityError> {
        let pair = Self {
            subscription: subscription.into(),
            account: account.into(),
        };
        pair.validate()?;
        Ok(pair)
    }

    pub fn validate(&self) -> Result<(), QuotaIdentityError> {
        if subscription_registry::by_id(&self.subscription).is_none() {
            return Err(QuotaIdentityError::UnknownSubscription);
        }
        if !canterlot_proto::limits::valid_account(&self.account) {
            return Err(QuotaIdentityError::InvalidAccount);
        }
        Ok(())
    }
}

impl std::fmt::Display for QuotaPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.subscription, self.account)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum QuotaIdentityError {
    #[error("unknown quota subscription")]
    UnknownSubscription,
    #[error("invalid quota account")]
    InvalidAccount,
    #[error("invalid binding key")]
    InvalidKey,
    #[error("invalid quota window")]
    InvalidWindow,
}

/// Группа провайдера в ключе потребителя: штатная однопровайдерная группа
/// харнесса или фактический непустой префикс до первого `/`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderGroup {
    Native,
    Prefix(String),
}

pub fn valid_harness(harness: &str) -> bool {
    !harness.is_empty()
        && harness.len() <= 40
        && harness
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && canterlot_proto::harness::provider_of(harness).is_some()
}

pub fn valid_group_prefix(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    value.len() <= 64
        && first.is_ascii_alphanumeric()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

impl ProviderGroup {
    pub fn parse(kind: &str, value: &str) -> Option<Self> {
        match (kind, value) {
            ("native", "") => Some(Self::Native),
            ("prefix", value) if valid_group_prefix(value) => Some(Self::Prefix(value.to_owned())),
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Prefix(_) => "prefix",
        }
    }

    pub fn value(&self) -> &str {
        match self {
            Self::Native => "",
            Self::Prefix(value) => value,
        }
    }

    pub fn is_valid_for_harness(&self, harness: &str) -> bool {
        match self {
            Self::Native => !is_multi_provider_harness(harness),
            Self::Prefix(_) => is_multi_provider_harness(harness),
        }
    }
}

pub fn is_multi_provider_harness(harness: &str) -> bool {
    matches!(
        canterlot_proto::harness::provider_of(harness),
        Some("pi" | "opencode")
    )
}

/// Единственный провайдер однопровайдерного харнесса, если он есть в реестре
/// подписок: только по нему старый ход без модели выводит свою пару без догадок
/// по имени модели или харнесса.
pub fn native_subscription_provider(harness: &str) -> Option<&'static str> {
    let provider = canterlot_proto::harness::provider_of(harness)?;
    if is_multi_provider_harness(harness) || subscription_registry::by_id(provider).is_none() {
        return None;
    }
    Some(provider)
}

/// Пара старого однопровайдерного хода без модели и печати: физический
/// провайдер и метка учётной записи совпадают с единственной подпиской харнесса.
pub fn legacy_native_pair(harness: &str, provider: &str, account: &str) -> Option<QuotaPair> {
    if native_subscription_provider(harness)? != provider
        || !canterlot_proto::limits::valid_account(account)
    {
        return None;
    }
    QuotaPair::new(provider, account).ok()
}

/// Настоящая цель старого нативного хода: только неожидаемый ход без модели на
/// однопровайдерном харнессе с известной подпиской. Многопровайдерные и чужие
/// модели сюда не попадают и не доказывают ни расход подписки, ни освобождение.
pub fn legacy_native_pair_for_delivery(
    legacy_unknown: bool,
    pending: bool,
    harness: &str,
    model: &str,
    account: &str,
) -> Option<QuotaPair> {
    if !legacy_unknown || pending || !model.is_empty() {
        return None;
    }
    let provider = canterlot_proto::harness::provider_of(harness)?;
    legacy_native_pair(harness, provider, account)
}

/// Группа привязки для настоящего старого нативного хода без модели.
pub fn legacy_native_group_for_delivery(
    legacy_unknown: bool,
    pending: bool,
    harness: &str,
    model: &str,
    account: &str,
) -> Option<ProviderGroup> {
    legacy_native_pair_for_delivery(legacy_unknown, pending, harness, model, account)?;
    Some(ProviderGroup::Native)
}

/// Фактический префикс модели до первого `/`: обе части должны быть непустыми.
pub fn split_model_prefix(model: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = model.split_once('/')?;
    (!prefix.is_empty() && !rest.is_empty()).then_some((prefix, rest))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyReason {
    UnknownHarness,
    MissingModel,
    LegacyModelId,
    UnconfirmedModel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoSubscription {
    Subscription(&'static str),
    Outside,
    Legacy(LegacyReason),
}

/// Автоматическое правило подписки по харнессу и полному id модели.
/// Только точные непустые префиксы: `openai` не ChatGPT, `opencode` не Go,
/// суффиксы и названия не участвуют.
pub fn auto_subscription(harness: &str, model: &str) -> AutoSubscription {
    let Some(provider) = canterlot_proto::harness::provider_of(harness) else {
        return AutoSubscription::Legacy(LegacyReason::UnknownHarness);
    };
    if model.is_empty() {
        return AutoSubscription::Legacy(LegacyReason::MissingModel);
    }
    match provider {
        "claude" => AutoSubscription::Subscription("claude"),
        "codex" => AutoSubscription::Subscription("codex"),
        "opencode" => match split_model_prefix(model) {
            Some(("opencode-go", _)) => AutoSubscription::Subscription("opencode"),
            Some(_) => AutoSubscription::Outside,
            None => AutoSubscription::Legacy(LegacyReason::LegacyModelId),
        },
        "pi" => match split_model_prefix(model) {
            Some(("kimi-coding", _)) => AutoSubscription::Subscription("kimi"),
            Some(("openai-codex", _)) => AutoSubscription::Subscription("codex"),
            Some(("opencode-go", _)) => AutoSubscription::Subscription("opencode"),
            Some(_) => AutoSubscription::Outside,
            None => AutoSubscription::Legacy(LegacyReason::LegacyModelId),
        },
        _ => AutoSubscription::Legacy(LegacyReason::UnknownHarness),
    }
}

/// Группа для ручного правила из модели: однопровайдерный харнесс — `native`,
/// остальные — точный префикс модели.
pub fn binding_group_for_model(harness: &str, model: &str) -> Result<ProviderGroup, LegacyReason> {
    if canterlot_proto::harness::provider_of(harness).is_none() {
        return Err(LegacyReason::UnknownHarness);
    }
    if model.is_empty() {
        return Err(LegacyReason::MissingModel);
    }
    if !is_multi_provider_harness(harness) {
        return Ok(ProviderGroup::Native);
    }
    match split_model_prefix(model) {
        Some((prefix, _)) if valid_group_prefix(prefix) => {
            Ok(ProviderGroup::Prefix(prefix.to_owned()))
        }
        _ => Err(LegacyReason::LegacyModelId),
    }
}

/// Прямой нативный источник своей подписки: его нельзя отвязать или перенаправить.
pub fn native_direct_subscription(harness: &str, group: &ProviderGroup) -> Option<&'static str> {
    match (canterlot_proto::harness::provider_of(harness)?, group) {
        ("claude", ProviderGroup::Native) => Some("claude"),
        ("codex", ProviderGroup::Native) => Some("codex"),
        ("opencode", ProviderGroup::Prefix(prefix)) if prefix == "opencode-go" => Some("opencode"),
        ("pi", ProviderGroup::Prefix(prefix)) if prefix == "kimi-coding" => Some("kimi"),
        _ => None,
    }
}

/// Ключ потребителя: машина, харнесс и группа провайдера.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BindingKey {
    pub machine_id: Uuid,
    pub harness: String,
    pub group: ProviderGroup,
}

impl BindingKey {
    pub fn new(
        machine_id: Uuid,
        harness: &str,
        group: ProviderGroup,
    ) -> Result<Self, QuotaIdentityError> {
        let key = Self {
            machine_id,
            harness: harness.to_owned(),
            group,
        };
        key.validate()?;
        Ok(key)
    }

    pub fn validate(&self) -> Result<(), QuotaIdentityError> {
        if self.machine_id.is_nil()
            || !valid_harness(&self.harness)
            || !self.group.is_valid_for_harness(&self.harness)
        {
            return Err(QuotaIdentityError::InvalidKey);
        }
        if let ProviderGroup::Prefix(prefix) = &self.group
            && !valid_group_prefix(prefix)
        {
            return Err(QuotaIdentityError::InvalidKey);
        }
        Ok(())
    }
}

/// Цель привязки: существующая пара подписка + метка или явное «Вне подписки».
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingTarget {
    Pair(QuotaPair),
    Outside,
}

impl BindingTarget {
    pub fn validate(&self) -> Result<(), QuotaIdentityError> {
        match self {
            Self::Pair(pair) => pair.validate(),
            Self::Outside => Ok(()),
        }
    }

    pub fn pair(&self) -> Option<&QuotaPair> {
        match self {
            Self::Pair(pair) => Some(pair),
            Self::Outside => None,
        }
    }
}

/// Записанное владельцем переопределение и ревизия, под которой оно создано.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingOverride {
    pub key: BindingKey,
    pub target: BindingTarget,
    pub revision: i64,
}

/// Замороженная идентичность привязки потребителя. `generation` хранит эпоху
/// ключа (включая метку ABA), `override_revision` — ревизию ручного правила.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingIdentity {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: String,
    pub group: ProviderGroup,
    pub physical_account: String,
    pub generation: i64,
    pub override_revision: Option<i64>,
}

impl BindingIdentity {
    pub fn key(&self) -> BindingKey {
        BindingKey {
            machine_id: self.machine_id,
            harness: self.harness.clone(),
            group: self.group.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionOrigin {
    Auto,
    Manual { revision: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingState {
    Missing,
    Observed,
}

/// Доказательство модели: подтверждённая модель хода не требует каталога,
/// ожидающая — только если id есть в каталоге; пустой/старый id не доказывает
/// ни подписку, ни освобождение.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelEvidence {
    Confirmed,
    PendingListed,
    PendingUnlisted,
    Legacy,
}

impl ModelEvidence {
    pub fn from_delivery(confirmed: bool, listed: bool) -> Self {
        if confirmed {
            Self::Confirmed
        } else if listed {
            Self::PendingListed
        } else {
            Self::PendingUnlisted
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictReason {
    ForeignOwner,
    UnknownTargetMachine,
    ConflictingLocalLabels {
        accounts: Vec<String>,
    },
    LocalSourceLabelMismatch {
        auto: String,
        local: Vec<String>,
    },
    ManualTargetUnavailable {
        pair: QuotaPair,
    },
    InvalidNativeOverride {
        key: BindingKey,
        target: BindingTarget,
    },
    InvalidStoredRule,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuotaIdentity {
    Subscription {
        pair: QuotaPair,
        origin: ResolutionOrigin,
        identity: BindingIdentity,
        readings: ReadingState,
        evidence: ModelEvidence,
    },
    Outside {
        origin: ResolutionOrigin,
        identity: BindingIdentity,
        evidence: ModelEvidence,
    },
    Conflict {
        reason: ConflictReason,
        identity: Option<BindingIdentity>,
        evidence: ModelEvidence,
    },
    LegacyUnknown {
        reason: LegacyReason,
        evidence: ModelEvidence,
    },
}

impl QuotaIdentity {
    pub fn pair(&self) -> Option<&QuotaPair> {
        match self {
            Self::Subscription { pair, .. } => Some(pair),
            _ => None,
        }
    }

    pub fn binding_identity(&self) -> Option<&BindingIdentity> {
        match self {
            Self::Subscription { identity, .. } | Self::Outside { identity, .. } => Some(identity),
            Self::Conflict { identity, .. } => identity.as_ref(),
            Self::LegacyUnknown { .. } => None,
        }
    }

    pub fn evidence(&self) -> ModelEvidence {
        match self {
            Self::Subscription { evidence, .. }
            | Self::Outside { evidence, .. }
            | Self::Conflict { evidence, .. }
            | Self::LegacyUnknown { evidence, .. } => *evidence,
        }
    }

    pub fn is_outside(&self) -> bool {
        matches!(self, Self::Outside { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotMachine {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotHarness {
    pub machine_id: Uuid,
    pub harness: String,
    pub provider: String,
    pub account: String,
    pub models: Vec<String>,
}

impl SnapshotHarness {
    pub fn lists_model(&self, model: &str) -> bool {
        self.models.iter().any(|id| id == model)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePair {
    pub pair: QuotaPair,
    pub machines: BTreeSet<Uuid>,
}

/// Монотонный страж снимка владельца: ревизия привязок, поколение правил и
/// поколения ключей. Сравнение до/после решения обнаруживает смену даже при
/// возврате метки A→B→A; время сюда не входит. Писатели привязок, правил и
/// каталога обязаны поднимать эти счётчики в той же транзакции, что и данные.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotGuard {
    pub owner_id: Uuid,
    pub binding_revision: i64,
    pub config_generation: i64,
    pub generations: BTreeMap<BindingKey, i64>,
}

/// Снимок владельца: физические источники, потребители, показания, ручные
/// привязки и поколения ключей. Загружается один раз на владельца; резолвер
/// чистый и не смешивает второй аккаунт того же провайдера с первым.
#[derive(Clone, Debug, Default)]
pub struct QuotaSnapshot {
    pub owner_id: Uuid,
    pub binding_revision: i64,
    pub config_generation: i64,
    pub machines: BTreeMap<Uuid, SnapshotMachine>,
    pub harnesses: BTreeMap<(Uuid, String), SnapshotHarness>,
    pub sources: BTreeMap<QuotaPair, SourcePair>,
    /// Подтверждённо переведённые старые области: прежний путь этой пары
    /// закрыт, пока пара живёт в именованном режиме.
    pub converted_legacy: BTreeMap<(Uuid, String), QuotaPair>,
    /// Пары, переведённые в именованный режим: старый путь не может
    /// привязаться к ним заново, в том числе ручным правилом.
    pub named_pairs: std::collections::BTreeSet<QuotaPair>,
    pub readings: BTreeMap<QuotaPair, ReadingState>,
    pub overrides: BTreeMap<BindingKey, BindingOverride>,
    pub generations: BTreeMap<BindingKey, i64>,
}

impl QuotaSnapshot {
    pub fn harness(&self, machine_id: Uuid, harness: &str) -> Option<&SnapshotHarness> {
        self.harnesses.get(&(machine_id, harness.to_owned()))
    }

    pub fn local_source_accounts(&self, machine_id: Uuid, subscription: &str) -> BTreeSet<String> {
        self.sources
            .values()
            .filter(|source| {
                source.pair.subscription == subscription && source.machines.contains(&machine_id)
            })
            .map(|source| source.pair.account.clone())
            .collect()
    }

    pub fn offered_pairs(&self) -> Vec<QuotaPair> {
        self.sources.keys().cloned().collect()
    }

    pub fn guard(&self) -> SnapshotGuard {
        SnapshotGuard {
            owner_id: self.owner_id,
            binding_revision: self.binding_revision,
            config_generation: self.config_generation,
            generations: self.generations.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolveQuery<'a> {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: &'a str,
    pub model: &'a str,
    pub evidence: ModelEvidence,
}

fn identity_for(
    query: &ResolveQuery<'_>,
    group: &ProviderGroup,
    physical_account: &str,
    generation: i64,
    override_revision: Option<i64>,
) -> BindingIdentity {
    BindingIdentity {
        owner_id: query.owner_id,
        machine_id: query.machine_id,
        harness: query.harness.to_owned(),
        group: group.clone(),
        physical_account: physical_account.to_owned(),
        generation,
        override_revision,
    }
}

/// Единственный чистый определитель квоты для маршрута, доставки, расписаний,
/// очереди и показа владельцу.
pub fn resolve(snapshot: &QuotaSnapshot, query: &ResolveQuery<'_>) -> QuotaIdentity {
    let evidence = query.evidence;
    if query.owner_id != snapshot.owner_id {
        return QuotaIdentity::Conflict {
            reason: ConflictReason::ForeignOwner,
            identity: None,
            evidence,
        };
    }
    if canterlot_proto::harness::provider_of(query.harness).is_none() {
        return QuotaIdentity::LegacyUnknown {
            reason: LegacyReason::UnknownHarness,
            evidence,
        };
    }
    if !snapshot.machines.contains_key(&query.machine_id) {
        return QuotaIdentity::Conflict {
            reason: ConflictReason::UnknownTargetMachine,
            identity: None,
            evidence,
        };
    }
    let group = match binding_group_for_model(query.harness, query.model) {
        Ok(group) => group,
        Err(reason) => return QuotaIdentity::LegacyUnknown { reason, evidence },
    };
    if matches!(
        evidence,
        ModelEvidence::PendingUnlisted | ModelEvidence::Legacy
    ) {
        return QuotaIdentity::LegacyUnknown {
            reason: if matches!(evidence, ModelEvidence::PendingUnlisted) {
                LegacyReason::UnconfirmedModel
            } else {
                LegacyReason::LegacyModelId
            },
            evidence,
        };
    }
    // Старая машина без строки каталога харнесса считается владельцем: это
    // прежнее правило `account` по умолчанию, а не догадка о чужой метке.
    let physical_account = snapshot
        .harness(query.machine_id, query.harness)
        .filter(|harness| canterlot_proto::limits::valid_account(&harness.account))
        .map(|harness| harness.account.clone())
        .unwrap_or_else(|| canterlot_proto::limits::OWNER_ACCOUNT.to_owned());
    let key = BindingKey {
        machine_id: query.machine_id,
        harness: query.harness.to_owned(),
        group: group.clone(),
    };
    let generation = snapshot.generations.get(&key).copied().unwrap_or(0);

    if let Some(rule) = snapshot.overrides.get(&key) {
        let identity = identity_for(
            query,
            &group,
            &physical_account,
            generation,
            Some(rule.revision),
        );
        if rule.target.validate().is_err() {
            return QuotaIdentity::Conflict {
                reason: ConflictReason::InvalidStoredRule,
                identity: Some(identity),
                evidence,
            };
        }
        if let Some(sub) = native_direct_subscription(query.harness, &group) {
            let own = BindingTarget::Pair(QuotaPair {
                subscription: sub.to_owned(),
                account: physical_account.clone(),
            });
            if rule.target != own {
                return QuotaIdentity::Conflict {
                    reason: ConflictReason::InvalidNativeOverride {
                        key: key.clone(),
                        target: rule.target.clone(),
                    },
                    identity: Some(identity),
                    evidence,
                };
            }
        }
        match &rule.target {
            BindingTarget::Pair(pair) => {
                if snapshot.named_pairs.contains(pair)
                    || snapshot
                        .converted_legacy
                        .get(&(query.machine_id, query.harness.to_owned()))
                        == Some(pair)
                {
                    return QuotaIdentity::Conflict {
                        reason: ConflictReason::ManualTargetUnavailable { pair: pair.clone() },
                        identity: Some(identity),
                        evidence,
                    };
                }
                if !snapshot.sources.contains_key(pair) {
                    return QuotaIdentity::Conflict {
                        reason: ConflictReason::ManualTargetUnavailable { pair: pair.clone() },
                        identity: Some(identity),
                        evidence,
                    };
                }
                let readings = snapshot
                    .readings
                    .get(pair)
                    .copied()
                    .unwrap_or(ReadingState::Missing);
                return QuotaIdentity::Subscription {
                    pair: pair.clone(),
                    origin: ResolutionOrigin::Manual {
                        revision: rule.revision,
                    },
                    identity,
                    readings,
                    evidence,
                };
            }
            BindingTarget::Outside => {
                return QuotaIdentity::Outside {
                    origin: ResolutionOrigin::Manual {
                        revision: rule.revision,
                    },
                    identity,
                    evidence,
                };
            }
        }
    }

    let identity = identity_for(query, &group, &physical_account, generation, None);
    match auto_subscription(query.harness, query.model) {
        AutoSubscription::Legacy(reason) => QuotaIdentity::LegacyUnknown { reason, evidence },
        AutoSubscription::Outside => QuotaIdentity::Outside {
            origin: ResolutionOrigin::Auto,
            identity,
            evidence,
        },
        AutoSubscription::Subscription(subscription) => {
            let pair = QuotaPair {
                subscription: subscription.to_owned(),
                account: physical_account,
            };
            if snapshot.named_pairs.contains(&pair)
                || snapshot
                    .converted_legacy
                    .get(&(query.machine_id, query.harness.to_owned()))
                    == Some(&pair)
            {
                return QuotaIdentity::Conflict {
                    reason: ConflictReason::ManualTargetUnavailable { pair },
                    identity: Some(identity),
                    evidence,
                };
            }
            let local: Vec<String> = snapshot
                .local_source_accounts(query.machine_id, subscription)
                .into_iter()
                .collect();
            if local.len() > 1 {
                return QuotaIdentity::Conflict {
                    reason: ConflictReason::ConflictingLocalLabels { accounts: local },
                    identity: Some(identity),
                    evidence,
                };
            }
            if canterlot_proto::harness::provider_of(query.harness) == Some("pi")
                && local.iter().any(|account| account != &pair.account)
            {
                return QuotaIdentity::Conflict {
                    reason: ConflictReason::LocalSourceLabelMismatch {
                        auto: pair.account.clone(),
                        local,
                    },
                    identity: Some(identity),
                    evidence,
                };
            }
            let readings = snapshot
                .readings
                .get(&pair)
                .copied()
                .unwrap_or(ReadingState::Missing);
            QuotaIdentity::Subscription {
                pair,
                origin: ResolutionOrigin::Auto,
                identity,
                readings,
                evidence,
            }
        }
    }
}

pub fn resolve_batch(snapshot: &QuotaSnapshot, queries: &[ResolveQuery<'_>]) -> Vec<QuotaIdentity> {
    queries
        .iter()
        .map(|query| resolve(snapshot, query))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BindingValidationError {
    #[error("invalid binding key")]
    InvalidKey,
    #[error("binding machine is not owned by the target owner")]
    ForeignMachine,
    #[error("binding machine or harness is not in the catalog")]
    KeyUnavailable,
    #[error("binding provider group is not present in the harness catalog")]
    GroupUnavailable,
    #[error("invalid binding target")]
    InvalidTarget,
    #[error("binding target pair is not offered for this owner")]
    TargetNotOffered,
    #[error("a native subscription cannot be detached or redirected")]
    NativeDetachment,
}

pub fn key_present(snapshot: &QuotaSnapshot, key: &BindingKey) -> bool {
    if !snapshot.machines.contains_key(&key.machine_id) {
        return false;
    }
    let Some(harness) = snapshot.harness(key.machine_id, &key.harness) else {
        return false;
    };
    match &key.group {
        ProviderGroup::Native => true,
        ProviderGroup::Prefix(prefix) => harness
            .models
            .iter()
            .any(|model| split_model_prefix(model).is_some_and(|(part, _)| part == prefix)),
    }
}

/// Строгая проверка ключа при записи: машина и харнесс владельца, группа есть в
/// каталоге. Сброс осиротевшего правила эту проверку не требует.
pub fn validate_key(
    snapshot: &QuotaSnapshot,
    key: &BindingKey,
) -> Result<(), BindingValidationError> {
    key.validate()
        .map_err(|_| BindingValidationError::InvalidKey)?;
    if !snapshot.machines.contains_key(&key.machine_id) {
        return Err(BindingValidationError::ForeignMachine);
    }
    let Some(harness) = snapshot.harness(key.machine_id, &key.harness) else {
        return Err(BindingValidationError::KeyUnavailable);
    };
    match &key.group {
        ProviderGroup::Native => Ok(()),
        ProviderGroup::Prefix(prefix) => {
            if harness
                .models
                .iter()
                .any(|model| split_model_prefix(model).is_some_and(|(part, _)| part == prefix))
            {
                Ok(())
            } else {
                Err(BindingValidationError::GroupUnavailable)
            }
        }
    }
}

/// Цель должна быть парой, реально предлагаемой машинами этого владельца, либо
/// явным «Вне подписки»; нативный источник нельзя отвязать или перенаправить.
pub fn validate_target(
    snapshot: &QuotaSnapshot,
    key: &BindingKey,
    target: &BindingTarget,
) -> Result<(), BindingValidationError> {
    target
        .validate()
        .map_err(|_| BindingValidationError::InvalidTarget)?;
    if let Some(subscription) = native_direct_subscription(&key.harness, &key.group) {
        let harness = snapshot
            .harness(key.machine_id, &key.harness)
            .ok_or(BindingValidationError::KeyUnavailable)?;
        let own = BindingTarget::Pair(QuotaPair {
            subscription: subscription.to_owned(),
            account: harness.account.clone(),
        });
        if target != &own {
            return Err(BindingValidationError::NativeDetachment);
        }
    }
    match target {
        BindingTarget::Pair(pair) => {
            if snapshot.sources.contains_key(pair) {
                Ok(())
            } else {
                Err(BindingValidationError::TargetNotOffered)
            }
        }
        BindingTarget::Outside => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingAvailability {
    Available,
    OrphanedKey,
    OrphanedTarget,
    InvalidNativeTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingView {
    pub key: BindingKey,
    pub target: BindingTarget,
    pub revision: i64,
    pub availability: BindingAvailability,
}

/// Показ всех сохранённых правил, включая осиротевшие: они остаются видимыми и
/// сбрасываемыми, но не подменяются автоматическим правилом.
pub fn binding_views(snapshot: &QuotaSnapshot) -> Vec<BindingView> {
    snapshot
        .overrides
        .values()
        .map(|rule| {
            let availability = if !key_present(snapshot, &rule.key) {
                BindingAvailability::OrphanedKey
            } else if let Some(subscription) =
                native_direct_subscription(&rule.key.harness, &rule.key.group)
            {
                let own = snapshot
                    .harness(rule.key.machine_id, &rule.key.harness)
                    .map(|harness| {
                        BindingTarget::Pair(QuotaPair {
                            subscription: subscription.to_owned(),
                            account: harness.account.clone(),
                        })
                    });
                if own.as_ref() != Some(&rule.target) {
                    BindingAvailability::InvalidNativeTarget
                } else if rule.target.validate().is_err() {
                    BindingAvailability::OrphanedTarget
                } else {
                    BindingAvailability::Available
                }
            } else if rule.target.validate().is_err() {
                BindingAvailability::OrphanedTarget
            } else if let Some(pair) = rule.target.pair()
                && !snapshot.sources.contains_key(pair)
            {
                BindingAvailability::OrphanedTarget
            } else {
                BindingAvailability::Available
            };
            BindingView {
                key: rule.key.clone(),
                target: rule.target.clone(),
                revision: rule.revision,
                availability,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(subscription: &str, account: &str) -> QuotaPair {
        QuotaPair::new(subscription, account).unwrap()
    }

    fn key(machine: Uuid, harness: &str, group: ProviderGroup) -> BindingKey {
        BindingKey::new(machine, harness, group).unwrap()
    }

    fn machine(snapshot: &mut QuotaSnapshot, id: Uuid, name: &str) {
        snapshot.machines.insert(
            id,
            SnapshotMachine {
                id,
                name: name.into(),
            },
        );
    }

    fn harness(
        snapshot: &mut QuotaSnapshot,
        machine_id: Uuid,
        harness: &str,
        provider: &str,
        account: &str,
        models: &[&str],
    ) {
        snapshot.harnesses.insert(
            (machine_id, harness.to_owned()),
            SnapshotHarness {
                machine_id,
                harness: harness.to_owned(),
                provider: provider.to_owned(),
                account: account.to_owned(),
                models: models.iter().map(|model| (*model).to_owned()).collect(),
            },
        );
    }

    fn source(snapshot: &mut QuotaSnapshot, pair: QuotaPair, machine_id: Uuid) {
        snapshot
            .sources
            .entry(pair.clone())
            .or_insert_with(|| SourcePair {
                pair,
                machines: BTreeSet::new(),
            })
            .machines
            .insert(machine_id);
    }

    fn query<'a>(owner: Uuid, machine: Uuid, harness: &'a str, model: &'a str) -> ResolveQuery<'a> {
        ResolveQuery {
            owner_id: owner,
            machine_id: machine,
            harness,
            model,
            evidence: ModelEvidence::Confirmed,
        }
    }

    #[test]
    fn automatic_rules_use_only_exact_nonempty_prefixes() {
        for (harness, model, expected) in [
            (
                "claude_code",
                "opus[1m]",
                AutoSubscription::Subscription("claude"),
            ),
            (
                "synthetic",
                "synthetic-large",
                AutoSubscription::Subscription("claude"),
            ),
            (
                "codex",
                "gpt-6.1-sol",
                AutoSubscription::Subscription("codex"),
            ),
            (
                "opencode",
                "opencode-go/deepseek-v4.1-flash",
                AutoSubscription::Subscription("opencode"),
            ),
            (
                "opencode",
                "opencode/anthropic-model",
                AutoSubscription::Outside,
            ),
            (
                "opencode",
                "anthropic/claude-opus",
                AutoSubscription::Outside,
            ),
            (
                "opencode",
                "opencode-go/",
                AutoSubscription::Legacy(LegacyReason::LegacyModelId),
            ),
            (
                "opencode",
                "opencode-go",
                AutoSubscription::Legacy(LegacyReason::LegacyModelId),
            ),
            (
                "pi",
                "kimi-coding/k3",
                AutoSubscription::Subscription("kimi"),
            ),
            (
                "pi",
                "openai-codex/gpt-6.1-sol",
                AutoSubscription::Subscription("codex"),
            ),
            (
                "pi",
                "opencode-go/deepseek-v4.1-flash",
                AutoSubscription::Subscription("opencode"),
            ),
            ("pi", "openai/gpt-6.1-sol", AutoSubscription::Outside),
            (
                "pi",
                "opencode/deepseek-v4.1-flash",
                AutoSubscription::Outside,
            ),
            ("pi", "mock/gemma", AutoSubscription::Outside),
            ("pi", "kimi-coding-extra/k3", AutoSubscription::Outside),
            (
                "pi",
                "kimi-coding",
                AutoSubscription::Legacy(LegacyReason::LegacyModelId),
            ),
            (
                "pi",
                "openai-codex/",
                AutoSubscription::Legacy(LegacyReason::LegacyModelId),
            ),
            (
                "pi",
                "",
                AutoSubscription::Legacy(LegacyReason::MissingModel),
            ),
            (
                "unknown",
                "kimi-coding/k3",
                AutoSubscription::Legacy(LegacyReason::UnknownHarness),
            ),
        ] {
            assert_eq!(
                auto_subscription(harness, model),
                expected,
                "{harness} {model}"
            );
        }
    }

    #[test]
    fn two_accounts_of_one_provider_resolve_independently() {
        let owner = Uuid::now_v7();
        let pi = Uuid::now_v7();
        let codex = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, pi, "pi-box");
        machine(&mut snapshot, codex, "codex-box");
        harness(
            &mut snapshot,
            pi,
            "pi",
            "pi",
            "work",
            &["openai-codex/gpt-6.1-sol", "kimi-coding/k3"],
        );
        harness(
            &mut snapshot,
            codex,
            "codex",
            "codex",
            "owner",
            &["gpt-6.1-sol"],
        );
        source(&mut snapshot, pair("codex", "owner"), codex);
        source(&mut snapshot, pair("codex", "work"), codex);
        source(&mut snapshot, pair("kimi", "work"), pi);
        snapshot
            .readings
            .insert(pair("codex", "work"), ReadingState::Observed);
        let identity = resolve(
            &snapshot,
            &query(owner, pi, "pi", "openai-codex/gpt-6.1-sol"),
        );
        let QuotaIdentity::Subscription {
            pair: resolved,
            readings,
            origin,
            ..
        } = identity
        else {
            panic!("expected subscription, got {identity:?}");
        };
        assert_eq!(resolved, pair("codex", "work"));
        assert_eq!(readings, ReadingState::Observed);
        assert_eq!(origin, ResolutionOrigin::Auto);
        // Соседняя метка owner того же провайдера не перетягивает Pi с меткой work.
        assert_eq!(
            resolve(&snapshot, &query(owner, pi, "pi", "kimi-coding/k3")).pair(),
            Some(&pair("kimi", "work"))
        );
    }

    #[test]
    fn missing_readings_stay_bound_and_do_not_become_outside() {
        let owner = Uuid::now_v7();
        let machine_id = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, machine_id, "m");
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "owner",
            &["openai-codex/gpt-6.1-sol"],
        );
        let identity = resolve(
            &snapshot,
            &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol"),
        );
        assert!(matches!(
            identity,
            QuotaIdentity::Subscription {
                readings: ReadingState::Missing,
                ..
            }
        ));
        assert!(resolve(&snapshot, &query(owner, machine_id, "pi", "openai/gpt")).is_outside());
    }

    #[test]
    fn pi_local_other_label_and_conflicting_labels_require_explicit_choice() {
        let owner = Uuid::now_v7();
        let machine_id = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, machine_id, "m");
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "owner",
            &["openai-codex/gpt-6.1-sol"],
        );
        harness(
            &mut snapshot,
            machine_id,
            "codex",
            "codex",
            "work",
            &["gpt-6.1-sol"],
        );
        source(&mut snapshot, pair("codex", "work"), machine_id);
        let mismatch = resolve(
            &snapshot,
            &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol"),
        );
        assert!(matches!(
            mismatch,
            QuotaIdentity::Conflict {
                reason: ConflictReason::LocalSourceLabelMismatch { .. },
                ..
            }
        ));
        // Даже удалённое показание с той же меткой owner не снимает локальный конфликт.
        let remote = Uuid::now_v7();
        machine(&mut snapshot, remote, "remote");
        harness(
            &mut snapshot,
            remote,
            "codex",
            "codex",
            "owner",
            &["gpt-6.1-sol"],
        );
        source(&mut snapshot, pair("codex", "owner"), remote);
        snapshot
            .readings
            .insert(pair("codex", "owner"), ReadingState::Observed);
        assert!(matches!(
            resolve(
                &snapshot,
                &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol")
            ),
            QuotaIdentity::Conflict {
                reason: ConflictReason::LocalSourceLabelMismatch { .. },
                ..
            }
        ));
        // Второй локальный ярлык той же подписки — конфликт локальных меток.
        harness(
            &mut snapshot,
            machine_id,
            "synthetic-codex",
            "codex",
            "owner",
            &["gpt-6.1-sol"],
        );
        source(&mut snapshot, pair("codex", "owner"), machine_id);
        assert!(matches!(
            resolve(
                &snapshot,
                &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol")
            ),
            QuotaIdentity::Conflict {
                reason: ConflictReason::ConflictingLocalLabels { .. },
                ..
            }
        ));
    }

    #[test]
    fn manual_override_beats_auto_and_orphan_is_not_auto_fallback() {
        let owner = Uuid::now_v7();
        let machine_id = Uuid::now_v7();
        let other_machine = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, machine_id, "m");
        machine(&mut snapshot, other_machine, "remote");
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "owner",
            &["openai-codex/gpt-6.1-sol", "openai/gpt-6.1-sol"],
        );
        harness(
            &mut snapshot,
            other_machine,
            "codex",
            "codex",
            "work",
            &["gpt-6.1-sol"],
        );
        source(&mut snapshot, pair("codex", "work"), other_machine);
        let key = key(
            machine_id,
            "pi",
            ProviderGroup::Prefix("openai-codex".into()),
        );
        snapshot.overrides.insert(
            key.clone(),
            BindingOverride {
                key: key.clone(),
                target: BindingTarget::Pair(pair("codex", "work")),
                revision: 1,
            },
        );
        let resolved = resolve(
            &snapshot,
            &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol"),
        );
        let QuotaIdentity::Subscription {
            pair: resolved_pair,
            origin,
            ..
        } = resolved
        else {
            panic!("expected manual subscription, got {resolved:?}");
        };
        assert_eq!(resolved_pair, pair("codex", "work"));
        assert_eq!(origin, ResolutionOrigin::Manual { revision: 1 });

        // Цель пропала из предложений владельца: конфликт, а не возврат к авто.
        snapshot.sources.clear();
        let orphaned = resolve(
            &snapshot,
            &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol"),
        );
        assert!(matches!(
            orphaned,
            QuotaIdentity::Conflict {
                reason: ConflictReason::ManualTargetUnavailable { .. },
                ..
            }
        ));
        let views = binding_views(&snapshot);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].availability, BindingAvailability::OrphanedTarget);

        // Сброс возвращает авто: без цели ручное правило больше не участвует.
        snapshot.overrides.remove(&key);
        assert_eq!(
            resolve(
                &snapshot,
                &query(owner, machine_id, "pi", "openai-codex/gpt-6.1-sol")
            )
            .pair(),
            Some(&pair("codex", "owner"))
        );
    }

    #[test]
    fn native_sources_cannot_be_detached_or_redirected() {
        let owner = Uuid::now_v7();
        let machine_id = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, machine_id, "m");
        harness(
            &mut snapshot,
            machine_id,
            "codex",
            "codex",
            "work",
            &["gpt-6.1-sol"],
        );
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "work",
            &["kimi-coding/k3"],
        );
        source(&mut snapshot, pair("codex", "work"), machine_id);
        source(&mut snapshot, pair("kimi", "work"), machine_id);
        let codex_key = key(machine_id, "codex", ProviderGroup::Native);
        assert_eq!(
            validate_target(&snapshot, &codex_key, &BindingTarget::Outside),
            Err(BindingValidationError::NativeDetachment)
        );
        assert_eq!(
            validate_target(
                &snapshot,
                &codex_key,
                &BindingTarget::Pair(pair("codex", "owner"))
            ),
            Err(BindingValidationError::NativeDetachment)
        );
        assert_eq!(
            validate_target(
                &snapshot,
                &codex_key,
                &BindingTarget::Pair(pair("codex", "work"))
            ),
            Ok(())
        );
        let kimi_key = key(
            machine_id,
            "pi",
            ProviderGroup::Prefix("kimi-coding".into()),
        );
        assert_eq!(
            validate_target(&snapshot, &kimi_key, &BindingTarget::Outside),
            Err(BindingValidationError::NativeDetachment)
        );
        // Кросс-харнесс Pi openai-codex не является нативным источником ChatGPT.
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "work",
            &["kimi-coding/k3", "openai-codex/gpt-6.1-sol"],
        );
        let pi_codex = key(
            machine_id,
            "pi",
            ProviderGroup::Prefix("openai-codex".into()),
        );
        assert_eq!(
            validate_target(&snapshot, &pi_codex, &BindingTarget::Outside),
            Ok(())
        );
        assert_eq!(
            validate_target(
                &snapshot,
                &pi_codex,
                &BindingTarget::Pair(pair("codex", "work"))
            ),
            Ok(())
        );
        assert_eq!(
            validate_target(
                &snapshot,
                &pi_codex,
                &BindingTarget::Pair(pair("codex", "other"))
            ),
            Err(BindingValidationError::TargetNotOffered)
        );
    }

    #[test]
    fn evidence_and_legacy_ids_stay_conservative() {
        let owner = Uuid::now_v7();
        let machine_id = Uuid::now_v7();
        let mut snapshot = QuotaSnapshot {
            owner_id: owner,
            ..Default::default()
        };
        machine(&mut snapshot, machine_id, "m");
        harness(
            &mut snapshot,
            machine_id,
            "pi",
            "pi",
            "owner",
            &["kimi-coding/k3", "openai/gpt", "legacy-model"],
        );
        let resolve_with = |model: &str, evidence: ModelEvidence| {
            let mut q = query(owner, machine_id, "pi", model);
            q.evidence = evidence;
            resolve(&snapshot, &q)
        };
        assert_eq!(
            resolve_with("kimi-coding/k3", ModelEvidence::Confirmed).pair(),
            Some(&pair("kimi", "owner"))
        );
        assert_eq!(
            resolve_with("kimi-coding/k3", ModelEvidence::PendingListed).pair(),
            Some(&pair("kimi", "owner"))
        );
        for evidence in [ModelEvidence::PendingUnlisted, ModelEvidence::Legacy] {
            assert!(matches!(
                resolve_with("kimi-coding/k3", evidence),
                QuotaIdentity::LegacyUnknown { .. }
            ));
        }
        // Голый id Pi — устаревший/неполный: ни подписки, ни освобождения.
        assert!(matches!(
            resolve_with("legacy-model", ModelEvidence::Confirmed),
            QuotaIdentity::LegacyUnknown {
                reason: LegacyReason::LegacyModelId,
                ..
            }
        ));
        assert!(matches!(
            resolve_with("", ModelEvidence::Confirmed),
            QuotaIdentity::LegacyUnknown {
                reason: LegacyReason::MissingModel,
                ..
            }
        ));
        let foreign = resolve(
            &snapshot,
            &query(Uuid::now_v7(), machine_id, "pi", "kimi-coding/k3"),
        );
        assert!(matches!(
            foreign,
            QuotaIdentity::Conflict {
                reason: ConflictReason::ForeignOwner,
                ..
            }
        ));
    }

    #[test]
    fn binding_key_validation_rejects_bad_shape() {
        let machine = Uuid::now_v7();
        assert!(BindingKey::new(Uuid::nil(), "pi", ProviderGroup::Native).is_err());
        assert!(BindingKey::new(machine, "pi", ProviderGroup::Native).is_err());
        assert!(BindingKey::new(machine, "codex", ProviderGroup::Prefix("x".into())).is_err());
        assert!(BindingKey::new(machine, "pi", ProviderGroup::Prefix(String::new())).is_err());
        assert!(
            BindingKey::new(machine, "pi", ProviderGroup::Prefix("openai-codex".into())).is_ok()
        );
        assert!(BindingKey::new(machine, "codex", ProviderGroup::Native).is_ok());
    }
}
