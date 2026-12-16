//! Настройка «Модели OpenCode» машины: какие провайдеры и модели воркер кладёт в каталог.
//! Отбор делает только воркер; здесь форма, проверка (те же правила, что у переменных
//! `CANTERLOT_OPENCODE_*`), хранение и сообщения потока управления.

use std::collections::BTreeMap;

use canterlot_proto::worker::v1::{
    OpenCodeCatalogOverview, OpenCodeModelFilter, OpenCodeProviderPatterns,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

/// Провайдер, который воркер показывает всегда (`GO_PROVIDER` его каталога).
pub const GO_PROVIDER: &str = "opencode-go";
const MAX_PROVIDERS: usize = 64;
const MAX_PATTERNS: usize = 64;

/// Идентификатор провайдера: начало идентификатора модели до первой `/`.
pub(crate) fn provider_id(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Идентификатор модели или шаблон: без пробелов, кавычек и разделителей списков.
pub(crate) fn model_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '\\' | ',' | '='))
}

/// Шаблон модели: `*` только в начале и в конце, как у загрузчика конфига воркера.
pub(crate) fn model_pattern(value: &str) -> bool {
    let core = value.strip_prefix('*').unwrap_or(value);
    let core = core.strip_suffix('*').unwrap_or(core);
    model_text(value) && !core.contains('*')
}

/// Значения тех же смыслов, что ключи `[opencode]`, плюс «только бесплатные».
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenCodeSetting {
    /// Провайдеры сверх `opencode-go`, который включён всегда.
    pub providers: Vec<String>,
    /// Шаблоны идентификаторов по провайдеру; провайдер без записи отдаёт все модели.
    #[serde(default)]
    pub provider_models: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub only_free: bool,
    /// `provider/model`, идущая первой; `null` — порядок задаёт OpenCode.
    #[serde(default)]
    pub default_model: Option<String>,
}

impl OpenCodeSetting {
    fn lists(&self, provider: &str) -> bool {
        provider == GO_PROVIDER || self.providers.iter().any(|name| name == provider)
    }

    /// Проверенное значение без повторов и без `opencode-go` в списке. Ошибка — имя поля.
    pub fn canonical(mut self) -> Result<Self, &'static str> {
        let mut providers: Vec<String> = Vec::new();
        for provider in std::mem::take(&mut self.providers) {
            if !provider_id(&provider) {
                return Err("providers");
            }
            if provider != GO_PROVIDER && !providers.contains(&provider) {
                providers.push(provider);
            }
        }
        if providers.len() > MAX_PROVIDERS {
            return Err("providers");
        }
        self.providers = providers;
        let mut provider_models = BTreeMap::new();
        for (provider, patterns) in std::mem::take(&mut self.provider_models) {
            let mut kept: Vec<String> = Vec::new();
            for pattern in patterns {
                if !model_pattern(&pattern) {
                    return Err("provider_models");
                }
                if !kept.contains(&pattern) {
                    kept.push(pattern);
                }
            }
            if !self.lists(&provider) || kept.is_empty() || kept.len() > MAX_PATTERNS {
                return Err("provider_models");
            }
            provider_models.insert(provider, kept);
        }
        self.provider_models = provider_models;
        if let Some(model) = &self.default_model {
            let listed = model
                .split_once('/')
                .is_some_and(|(provider, id)| self.lists(provider) && model_text(id));
            if !listed {
                return Err("default_model");
            }
        }
        Ok(self)
    }

    pub fn to_message(&self) -> OpenCodeModelFilter {
        OpenCodeModelFilter {
            providers: self.providers.clone(),
            provider_models: self
                .provider_models
                .iter()
                .map(|(provider, patterns)| OpenCodeProviderPatterns {
                    provider: provider.clone(),
                    patterns: patterns.clone(),
                })
                .collect(),
            only_free: self.only_free,
            default_model: self.default_model.clone().unwrap_or_default(),
        }
    }

    pub fn from_message(message: &OpenCodeModelFilter) -> Self {
        Self {
            providers: message.providers.clone(),
            provider_models: message
                .provider_models
                .iter()
                .map(|entry| (entry.provider.clone(), entry.patterns.clone()))
                .collect(),
            only_free: message.only_free,
            default_model: Some(message.default_model.clone()).filter(|model| !model.is_empty()),
        }
    }
}

/// Модель есть в каталоге харнесса (`machine_harnesses.models`). Пустой каталог или его
/// отсутствие ничего не запрещают: воркер ещё не отчитался, и отказывать вслепую нельзя.
pub fn model_allowed(models: &serde_json::Value, model: &str) -> bool {
    models.as_array().is_none_or(|list| {
        list.is_empty() || list.iter().any(|entry| entry["id"].as_str() == Some(model))
    })
}

/// Провайдер машины, чьи модели отдаёт OpenCode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct OpenCodeProvider {
    pub id: String,
    pub models: u32,
    /// Сколько из них бесплатных.
    pub free: u32,
}

pub fn providers(overview: &OpenCodeCatalogOverview) -> Vec<OpenCodeProvider> {
    overview
        .providers
        .iter()
        .filter(|provider| provider_id(&provider.id))
        .map(|provider| OpenCodeProvider {
            id: provider.id.clone(),
            models: provider.models,
            free: provider.free,
        })
        .collect()
}

pub async fn load(
    conn: &mut PgConnection,
    machine: Uuid,
) -> Result<Option<OpenCodeSetting>, sqlx::Error> {
    let stored: Option<sqlx::types::Json<OpenCodeSetting>> =
        sqlx::query_scalar("select setting from machine_opencode_catalog where machine_id=$1")
            .bind(machine)
            .fetch_optional(conn)
            .await?;
    Ok(stored.map(|json| json.0))
}

/// `None` снимает настройку: воркер вернётся к worker.toml.
pub async fn save(
    conn: &mut PgConnection,
    machine: Uuid,
    setting: Option<&OpenCodeSetting>,
) -> Result<(), sqlx::Error> {
    match setting {
        Some(setting) => {
            sqlx::query(
                "insert into machine_opencode_catalog(machine_id,setting) values($1,$2)
                 on conflict (machine_id)
                 do update set setting=excluded.setting, updated_at=clock_timestamp()",
            )
            .bind(machine)
            .bind(sqlx::types::Json(setting))
            .execute(conn)
            .await?;
        }
        None => {
            sqlx::query("delete from machine_opencode_catalog where machine_id=$1")
                .bind(machine)
                .execute(conn)
                .await?;
        }
    }
    Ok(())
}

/// Ревизия значения для карточки агента: меняется вместе с ним, JavaScript её не округлит.
pub fn revision(setting: Option<&OpenCodeSetting>) -> i64 {
    crate::session_tools::owner_settings::js_safe_revision(
        &serde_json::to_value(setting).expect("a settings value is JSON"),
    )
}

/// Модель принадлежит провайдеру Go по точному префиксу `opencode-go/`.
pub(crate) fn has_go_model(model: &str) -> bool {
    model
        .split_once('/')
        .is_some_and(|(provider, id)| provider == GO_PROVIDER && !id.is_empty())
}

/// Пропал ли OpenCode Go в последнем принятом каталоге машины.
pub async fn machine_go_missing(
    conn: &mut PgConnection,
    machine: Uuid,
) -> Result<bool, sqlx::Error> {
    let missing: Option<bool> = sqlx::query_scalar(
        "select opencode_go_missing from machine_catalog_state where machine_id=$1",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(missing.unwrap_or(false))
}

/// Учитывает принятый каталог OpenCode машины. Пустой список и отсутствие OpenCode в
/// отчёте ничего не доказывают; потеря всех моделей `opencode-go/` после уже
/// подтверждённого Go включает предупреждение, возврат Go снимает его. Прежний
/// принятый снимок `machine_harnesses` тоже подтверждает Go при обновлении установки.
pub(crate) async fn observe_report_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    opencode_models: Option<&[String]>,
    previous_models: Option<&[String]>,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let stored: Option<(bool, bool)> = sqlx::query_as(
        "select opencode_go_seen,opencode_go_missing
           from machine_catalog_state where machine_id=$1",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    let prior_go =
        previous_models.is_some_and(|models| models.iter().any(|model| has_go_model(model)));
    let stored_seen = stored.map(|(seen, _)| seen).unwrap_or(false);
    let missing = stored.map(|(_, missing)| missing).unwrap_or(false);
    let seen = stored_seen || prior_go;
    let (next_seen, next_missing) = match opencode_models.filter(|models| !models.is_empty()) {
        None => (seen, missing),
        Some(models) => {
            let go = models.iter().any(|model| has_go_model(model));
            if go {
                (true, false)
            } else if seen {
                (true, true)
            } else {
                (false, false)
            }
        }
    };
    let changed = stored != Some((next_seen, next_missing));
    if changed && (stored.is_some() || next_seen || next_missing) {
        sqlx::query(
            "insert into machine_catalog_state
                (machine_id,opencode_go_seen,opencode_go_missing,opencode_go_missing_since)
             values($1,$2,$3,case when $3 then $4 end)
             on conflict(machine_id) do update set
                opencode_go_seen=excluded.opencode_go_seen,
                opencode_go_missing=excluded.opencode_go_missing,
                opencode_go_missing_since=case when excluded.opencode_go_missing
                    then coalesce(machine_catalog_state.opencode_go_missing_since,
                                  excluded.opencode_go_missing_since)
                    else null end,
                updated_at=clock_timestamp()",
        )
        .bind(machine)
        .bind(next_seen)
        .bind(next_missing)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(next_missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_models_use_the_exact_provider_prefix() {
        assert!(has_go_model("opencode-go/deepseek"));
        assert!(has_go_model("opencode-go/beam-free"));
        assert!(!has_go_model("opencode-go"));
        assert!(!has_go_model("opencode-go/"));
        assert!(!has_go_model("opencode/deepseek"));
        assert!(!has_go_model("openrouter/opencode-go/x"));
    }
}
