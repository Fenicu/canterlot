//! Структурная проверка объявлений именованных профилей Go.
//!
//! Объявления несут только публичные имена, стабильные UUID, закрытые
//! состояния и полные ID моделей. Ключи, пути, отпечатки, переменные и
//! сообщения провайдера сюда не входят; размеры и связи ограничены до записи.

use std::collections::BTreeSet;

use crate::limits::valid_account;
use crate::worker::v1::{
    GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoSourceDeclaration, GoSourceState,
};

/// Согласованная возможность объявлений именованных профилей Go.
pub const CAPABILITY_GO_DECLARATIONS_V1: &str = "go_declarations_v1";
/// Единственная известная версия схемы объявлений.
pub const SCHEMA_VERSION: u32 = 2;
/// Верхние границы одного снимка.
pub const MAX_DECLARED_SOURCES: usize = 16;
pub const MAX_DECLARED_LAUNCHES: usize = 32;
pub const MAX_DECLARED_MODELS: usize = 64;
pub const MAX_DECLARED_EFFORTS: usize = 16;
pub const MAX_EFFORT_BYTES: usize = 64;
/// Длина полного ID модели Go (как в адаптере).
pub const MAX_DECLARED_MODEL_BYTES: usize = 256;

/// Канонический ненулевой UUID строчными hex-символами: та же форма, что у
/// реестра воркера и закреплённых запросов опроса.
pub fn canonical_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
        })
        && !bytes.iter().all(|byte| *byte == b'0' || *byte == b'-')
}

/// Полный ID модели Go: только `opencode-go/<id>` без лишних слэшей,
/// управляющих символов и шаблонных звёзд.
/// Полный ID уровня усилий объявления: непустой, ограниченной длины, без
/// управляющих и пробельных символов и без шаблонных знаков.
pub fn valid_launch_effort(effort: &str) -> bool {
    !effort.is_empty()
        && effort.len() <= MAX_EFFORT_BYTES
        && !effort
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '*' | '/' | '{' | '}'))
}

pub fn valid_launch_model(model: &str) -> bool {
    let Some(id) = model.strip_prefix("opencode-go/") else {
        return false;
    };
    !id.is_empty()
        && model.len() <= MAX_DECLARED_MODEL_BYTES
        && !id.contains('/')
        && !id
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '*')
}

fn valid_source(declaration: &GoSourceDeclaration) -> bool {
    GoSourceState::try_from(declaration.source_state)
        .is_ok_and(|state| !matches!(state, GoSourceState::Unspecified))
        && valid_account(&declaration.account)
        && canonical_uuid(&declaration.profile_id)
        && canonical_uuid(&declaration.binding_revision)
}

fn valid_model_details(declaration: &GoLaunchDeclaration) -> bool {
    let Ok(state) = GoCatalogState::try_from(declaration.catalog_state) else {
        return false;
    };
    if !matches!(state, GoCatalogState::Ready) {
        // Неподтверждённый каталог не может тайком нести список моделей или усилий.
        return declaration.models.is_empty() && declaration.model_details.is_empty();
    }
    if declaration.models.is_empty() || declaration.model_details.len() != declaration.models.len()
    {
        return false;
    }
    let mut models = BTreeSet::new();
    if !declaration
        .models
        .iter()
        .all(|model| valid_launch_model(model) && models.insert(model.as_str()))
    {
        return false;
    }
    let mut detailed = BTreeSet::new();
    for detail in &declaration.model_details {
        if !valid_launch_model(&detail.model)
            || !models.contains(detail.model.as_str())
            || !detailed.insert(detail.model.as_str())
            || detail.efforts.is_empty()
            || detail.efforts.len() > MAX_DECLARED_EFFORTS
        {
            return false;
        }
        let mut efforts = BTreeSet::new();
        if !detail
            .efforts
            .iter()
            .all(|effort| valid_launch_effort(effort) && efforts.insert(effort.as_str()))
        {
            return false;
        }
        if !valid_launch_effort(&detail.default_effort)
            || !efforts.contains(detail.default_effort.as_str())
        {
            return false;
        }
    }
    detailed.len() == models.len()
}

fn valid_launch(declaration: &GoLaunchDeclaration) -> bool {
    let Ok(state) = GoCatalogState::try_from(declaration.catalog_state) else {
        return false;
    };
    if matches!(state, GoCatalogState::Unspecified)
        || !matches!(declaration.harness.as_str(), "pi" | "opencode")
        || !valid_account(&declaration.account)
        || !canonical_uuid(&declaration.profile_id)
        || !canonical_uuid(&declaration.binding_revision)
        || declaration.models.len() > MAX_DECLARED_MODELS
    {
        return false;
    }
    valid_model_details(declaration)
}

/// Полная структурная проверка снимка объявлений: версия, границы, закрытые
/// состояния, отсутствие повторов и связь запуска с источником того же профиля
/// и ревизии. Семантика свежести и поколений проверяется хабом отдельно.
pub fn valid_declarations(declarations: &GoDeclarations) -> bool {
    if declarations.schema_version != SCHEMA_VERSION
        || declarations.sources.len() > MAX_DECLARED_SOURCES
        || declarations.launches.len() > MAX_DECLARED_LAUNCHES
    {
        return false;
    }
    let mut accounts = BTreeSet::new();
    let mut profiles = BTreeSet::new();
    let mut revisions = BTreeSet::new();
    for source in &declarations.sources {
        if !valid_source(source)
            || !accounts.insert(source.account.as_str())
            || !profiles.insert(source.profile_id.as_str())
            || !revisions.insert(source.binding_revision.as_str())
        {
            return false;
        }
    }
    let mut launches = BTreeSet::new();
    for launch in &declarations.launches {
        if !valid_launch(launch)
            || !launches.insert((launch.harness.as_str(), launch.account.as_str()))
        {
            return false;
        }
        let Some(source) = declarations
            .sources
            .iter()
            .find(|source| source.account == launch.account)
        else {
            return false;
        };
        if source.profile_id != launch.profile_id
            || source.binding_revision != launch.binding_revision
        {
            return false;
        }
    }
    true
}

/// Пустой снимок поддерживающей стороны: заменяет прежние объявления, а не
/// означает «возможность не согласована».
pub fn empty_declarations() -> GoDeclarations {
    GoDeclarations {
        schema_version: SCHEMA_VERSION,
        sources: Vec::new(),
        launches: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_snapshot_is_valid_and_has_explicit_schema() {
        let empty = empty_declarations();
        assert_eq!(empty.schema_version, SCHEMA_VERSION);
        assert!(valid_declarations(&empty));
    }
}
