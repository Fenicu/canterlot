//! Сбор объявлений именованных профилей Go из локального реестра и
//! подтверждённого каталога конкретного профиля.
//!
//! Обычный путь не читает файлы в асинхронном цикле: снимок реестра строится
//! в блокирующей задаче. Каталог моделей берётся только у источника,
//! доказавшего профиль и харнесс; глобальный каталог харнесса и вход владельца
//! для синтеза не используются. Пока интерфейс по-профильного каталога
//! адаптеров не готов, штатный источник честно отвечает `unsupported`.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::go_declarations::{
    MAX_DECLARED_EFFORTS, MAX_DECLARED_LAUNCHES, MAX_DECLARED_MODELS, MAX_DECLARED_SOURCES,
    SCHEMA_VERSION, canonical_uuid, valid_launch_effort, valid_launch_model,
};
use canterlot_proto::limits::valid_account;
use canterlot_proto::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
    GoSourceState,
};

use crate::go_profiles::{PublicProfile, PublicStatus};

/// Публичное описание профиля для вопроса о каталоге: без ключа, путей и отпечатков.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoProfileDescriptor {
    pub account: String,
    pub profile_id: String,
    pub binding_revision: String,
    pub harnesses: Vec<String>,
    pub source_state: String,
}

/// Доказательство каталога для одного харнесса одного профиля.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogEvidence {
    Ready(Vec<GoLaunchModel>),
    Missing,
    Stale,
    Uncertain,
    Unsupported,
}

/// Каталог конкретного харнесса, полученный для конкретного профиля.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessCatalogEvidence {
    pub harness: String,
    pub evidence: CatalogEvidence,
}

/// Маленький типизированный шов будущего по-профильного обнаружения адаптеров.
/// Реализация обязана отвечать только за переданный профиль и его харнессы.
pub trait GoCatalogDiscovery: Send + Sync {
    fn evidence(&self, profile: &GoProfileDescriptor) -> Vec<HarnessCatalogEvidence>;
}

/// Явный отказ построения полного снимка: молча урезать или притворяться пустым
/// набором нельзя, иначе хаб примет неполный снимок за полную замену.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoDiscoveryError {
    OverCapacity,
}

/// Штатный источник при ещё не согласованном интерфейсе адаптеров: каталог
/// профиля не доказан, поэтому запуск не разрешается.
pub struct UnsupportedCatalogDiscovery;

impl GoCatalogDiscovery for UnsupportedCatalogDiscovery {
    fn evidence(&self, profile: &GoProfileDescriptor) -> Vec<HarnessCatalogEvidence> {
        profile
            .harnesses
            .iter()
            .map(|harness| HarnessCatalogEvidence {
                harness: harness.clone(),
                evidence: CatalogEvidence::Unsupported,
            })
            .collect()
    }
}

fn source_state(state: &str) -> GoSourceState {
    match state {
        "ok" => GoSourceState::Ready,
        "missing" => GoSourceState::Missing,
        "changed" => GoSourceState::Changed,
        "linked" => GoSourceState::Linked,
        "overpermissive" => GoSourceState::Overpermissive,
        _ => GoSourceState::Invalid,
    }
}

pub(crate) fn valid_profile_shape(profile: &PublicProfile) -> bool {
    valid_account(&profile.account)
        && canonical_uuid(&profile.profile_id)
        && canonical_uuid(&profile.binding_revision)
}

pub(crate) fn allowed_harnesses(profile: &PublicProfile) -> Vec<String> {
    let mut harnesses: BTreeSet<&str> = BTreeSet::new();
    for harness in &profile.harnesses {
        if matches!(harness.as_str(), "pi" | "opencode") {
            harnesses.insert(harness.as_str());
        }
    }
    harnesses.into_iter().map(str::to_owned).collect()
}

fn catalog_claim(evidence: Option<CatalogEvidence>) -> (GoCatalogState, Vec<GoLaunchModel>) {
    match evidence {
        Some(CatalogEvidence::Ready(models)) => {
            if models.is_empty() || models.len() > MAX_DECLARED_MODELS {
                return (GoCatalogState::Uncertain, Vec::new());
            }
            let mut accepted: BTreeMap<String, GoLaunchModel> = BTreeMap::new();
            for model in models {
                if !valid_launch_model(&model.model)
                    || accepted.contains_key(&model.model)
                    || model.efforts.is_empty()
                    || model.efforts.len() > MAX_DECLARED_EFFORTS
                {
                    return (GoCatalogState::Uncertain, Vec::new());
                }
                let mut efforts = BTreeSet::new();
                if !model
                    .efforts
                    .iter()
                    .all(|effort| valid_launch_effort(effort) && efforts.insert(effort.as_str()))
                    || !valid_launch_effort(&model.default_effort)
                    || !efforts.contains(model.default_effort.as_str())
                {
                    // Список моделей — единое доказательство: повреждённая или
                    // противоречивая часть не оставляет «похожий» готовый остаток.
                    return (GoCatalogState::Uncertain, Vec::new());
                }
                accepted.insert(model.model.clone(), model);
            }
            (GoCatalogState::Ready, accepted.into_values().collect())
        }
        Some(CatalogEvidence::Missing) => (GoCatalogState::Missing, Vec::new()),
        Some(CatalogEvidence::Stale) => (GoCatalogState::Stale, Vec::new()),
        Some(CatalogEvidence::Uncertain) | None => (GoCatalogState::Uncertain, Vec::new()),
        Some(CatalogEvidence::Unsupported) => (GoCatalogState::Unsupported, Vec::new()),
    }
}

/// Построить полный снимок объявлений по публичному статусу реестра и
/// доверенному источнику каталога. Ошибки формы не превращаются в догадку:
/// такой профиль не попадает в снимок как разрешённый запуск.
pub fn declarations_from_status(
    status: &PublicStatus,
    discovery: &dyn GoCatalogDiscovery,
) -> Result<GoDeclarations, GoDiscoveryError> {
    declarations_from_status_excluding(status, discovery, &BTreeSet::new())
}

/// Тот же снимок, но учётные записи, назначенные секциями `[go_profiles.*]`
/// только для опроса, объявляются только источниками: без каталога запуска и
/// без обращения к исполнителю проб.
pub fn declarations_from_status_excluding(
    status: &PublicStatus,
    discovery: &dyn GoCatalogDiscovery,
    usage_only: &BTreeSet<String>,
) -> Result<GoDeclarations, GoDiscoveryError> {
    let mut profiles: Vec<&PublicProfile> = status
        .profiles
        .iter()
        .filter(|profile| valid_profile_shape(profile))
        .collect();
    profiles.sort_by(|a, b| a.account.cmp(&b.account));
    if profiles.len() > MAX_DECLARED_SOURCES {
        return Err(GoDiscoveryError::OverCapacity);
    }
    let launched_count: usize = profiles
        .iter()
        .filter(|profile| !usage_only.contains(&profile.account))
        .map(|profile| allowed_harnesses(profile).len())
        .sum();
    if launched_count > MAX_DECLARED_LAUNCHES {
        return Err(GoDiscoveryError::OverCapacity);
    }
    let mut sources = Vec::with_capacity(profiles.len());
    let mut launches = Vec::with_capacity(launched_count);
    for profile in profiles {
        let harnesses = allowed_harnesses(profile);
        let allowed: BTreeSet<&str> = harnesses.iter().map(String::as_str).collect();
        let descriptor = GoProfileDescriptor {
            account: profile.account.clone(),
            profile_id: profile.profile_id.clone(),
            binding_revision: profile.binding_revision.clone(),
            harnesses: harnesses.clone(),
            source_state: profile.source_state.clone(),
        };
        let mut evidence: BTreeMap<String, CatalogEvidence> = BTreeMap::new();
        let mut contradictory: BTreeSet<String> = BTreeSet::new();
        if !usage_only.contains(&profile.account) {
            for entry in discovery.evidence(&descriptor) {
                if !allowed.contains(entry.harness.as_str()) {
                    continue;
                }
                if evidence
                    .insert(entry.harness.clone(), entry.evidence)
                    .is_some()
                {
                    contradictory.insert(entry.harness);
                }
            }
        }
        sources.push(GoSourceDeclaration {
            account: profile.account.clone(),
            profile_id: profile.profile_id.clone(),
            binding_revision: profile.binding_revision.clone(),
            source_state: source_state(&profile.source_state) as i32,
        });
        if usage_only.contains(&profile.account) {
            continue;
        }
        for harness in harnesses {
            // Доказательство другого харнесса не синтезируется в разрешённый запуск;
            // спор или порча одного харнесса не заражают здоровых соседей.
            let (state, models) = if contradictory.contains(&harness) {
                (GoCatalogState::Uncertain, Vec::new())
            } else {
                catalog_claim(evidence.remove(&harness))
            };
            launches.push(GoLaunchDeclaration {
                harness,
                account: profile.account.clone(),
                profile_id: profile.profile_id.clone(),
                binding_revision: profile.binding_revision.clone(),
                catalog_state: state as i32,
                models: models.iter().map(|detail| detail.model.clone()).collect(),
                model_details: models,
            });
        }
    }
    Ok(GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources,
        launches,
    })
}
