//! Структурная проверка снимка нативного каталога подготовленных профилей Go.
//!
//! Снимок отделён от v1 объявлений и не повторяет их закрепления источника:
//! здесь только публичное имя локального профиля, харнесс, непрозрачная
//! локальная личность с явной ревизией, ссылка на учётную запись источника
//! опроса и точные строки моделей. Пути, метки подключений и секреты в снимок
//! не входят.

use std::collections::BTreeSet;

use crate::go_declarations::{
    MAX_DECLARED_EFFORTS, MAX_DECLARED_MODELS, canonical_uuid, valid_launch_effort,
    valid_launch_model,
};
use crate::limits::valid_account;
use crate::worker::v1::{GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry};

/// Согласованная возможность нативного каталога подготовленных профилей Go.
pub const CAPABILITY_GO_NATIVE_CATALOG_V1: &str = "go_native_catalog_v1";
/// Версия схемы сообщения нативного каталога.
pub const SCHEMA_VERSION: u32 = 1;
/// Верхняя граница числа локальных профилей в одном снимке.
pub const MAX_ENTRIES: usize = 32;

fn valid_models(models: &[GoLaunchModel]) -> bool {
    if models.is_empty() || models.len() > MAX_DECLARED_MODELS {
        return false;
    }
    let mut seen = BTreeSet::new();
    for model in models {
        if !valid_launch_model(&model.model)
            || !seen.insert(model.model.as_str())
            || model.efforts.is_empty()
            || model.efforts.len() > MAX_DECLARED_EFFORTS
        {
            return false;
        }
        let mut efforts = BTreeSet::new();
        if !model
            .efforts
            .iter()
            .all(|effort| valid_launch_effort(effort) && efforts.insert(effort.as_str()))
            || !valid_launch_effort(&model.default_effort)
            || !efforts.contains(model.default_effort.as_str())
        {
            return false;
        }
    }
    true
}

/// Проверка одной записи: закрытые состояния, канонические идентификаторы и
/// отсутствие моделей у неготового профиля.
pub fn valid_entry(entry: &GoNativeCatalogEntry) -> bool {
    let Ok(state) = GoCatalogState::try_from(entry.catalog_state) else {
        return false;
    };
    if matches!(state, GoCatalogState::Unspecified)
        || !valid_account(&entry.profile_name)
        || !matches!(entry.harness.as_str(), "pi" | "opencode")
        || !canonical_uuid(&entry.native_profile_id)
        || !canonical_uuid(&entry.native_revision)
        || !valid_account(&entry.usage_source)
    {
        return false;
    }
    if matches!(state, GoCatalogState::Ready) {
        valid_models(&entry.models)
    } else {
        // Неподтверждённый каталог не может тайком нести список моделей.
        entry.models.is_empty()
    }
}

/// Полная проверка снимка: версия схемы, границы, отсутствие повторов имён,
/// локальных личностей и ссылок на источник. Свежесть и права запуска
/// проверяет потребитель по собственным согласованным данным.
pub fn valid_native_catalog(catalog: &GoNativeCatalog) -> bool {
    if catalog.schema_version != SCHEMA_VERSION
        || catalog.entries.len() > MAX_ENTRIES
        || catalog.entries.len() + catalog.pending_profiles.len() > MAX_ENTRIES
    {
        return false;
    }
    let mut names = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut sources = BTreeSet::new();
    if !catalog.entries.iter().all(|entry| {
        valid_entry(entry)
            && names.insert(entry.profile_name.as_str())
            && identities.insert(entry.native_profile_id.as_str())
            && sources.insert(entry.usage_source.as_str())
    }) {
        return false;
    }
    let mut pending = BTreeSet::new();
    catalog.pending_profiles.iter().all(|name| {
        valid_account(name) && !names.contains(name.as_str()) && pending.insert(name.as_str())
    })
}

/// Пустой явный снимок: заменяет прежние записи, а не означает отсутствие поля.
pub fn empty_native_catalog() -> GoNativeCatalog {
    GoNativeCatalog {
        schema_version: SCHEMA_VERSION,
        entries: Vec::new(),
        pending_profiles: Vec::new(),
    }
}
